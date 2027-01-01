//! `ck config status` for a person. `--json` keeps every member of the reply.

use std::fmt::Write;

use serde_json::Value;
use subc_control::config::{ConfigStatus, WITHOUT_A_QUESTION_HERE};
use subc_daemon::{
    config_gate::settings_file_problem,
    cortexkit_modules::{display_name, PROJECT_WITHOUT_A_QUESTION},
};

use super::{super::safety_cli::plain_text, terminal_safe_string};

/// `None` when the reply isn't one this version can read; the caller then
/// prints it as it is.
pub(super) fn text(reply: &Value) -> Option<String> {
    text_for(
        reply,
        subc_core::setup::presentation::alfonso_is_installed(),
    )
}

fn text_for(reply: &Value, alfonso: bool) -> Option<String> {
    let status: ConfigStatus = serde_json::from_value(reply.get("status")?.clone()).ok()?;
    let mut text = String::new();
    let on = match status.state.as_str() {
        "stamped" => {
            let _ = writeln!(text, "Settings protection is on{}.", since(&status));
            true
        }
        "unstamped" => {
            let _ = writeln!(
                text,
                "Settings protection is off{}. CortexKit uses its settings files as they are.",
                since(&status)
            );
            false
        }
        _ => {
            let _ = writeln!(
                text,
                "{}",
                subc_control::StoppedReason::store_unreadable().message
            );
            false
        }
    };
    if on {
        waiting(&status, &mut text, alfonso);
        after_updates(&status, &mut text);
    }
    if let Some(keys) = status.approvers.as_ref().filter(|keys| keys.waiting > 0) {
        let _ = writeln!(
            text,
            "Approval keys waiting for permission: {}. See them with ck config approvers.",
            keys.waiting
        );
    }
    if !status.file_errors.is_empty() {
        text.push_str("\nSettings files with a problem:\n");
        for row in &status.file_errors {
            let problem = settings_file_problem(&row.module_id, &row.error);
            let _ = writeln!(
                text,
                "  {}: {}",
                terminal_safe_string(&name(&row.module_id)),
                plain_text(&problem)
            );
        }
    }
    unused_lines(&status, &mut text);
    text.push_str("\nEvery detail: ck config status --json\n");
    Some(text)
}

/// " since 24 December 2026, 21:40" in this computer's time, or nothing when the
/// service doesn't know.
fn since(status: &ConfigStatus) -> String {
    status
        .approval
        .as_ref()
        .and_then(|approval| i64::try_from(approval.since_ms?).ok())
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|at| {
            at.with_timezone(&chrono::Local)
                .format(" since %-d %B %Y, %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

fn waiting(status: &ConfigStatus, text: &mut String, alfonso: bool) {
    let programs = status.waiting_programs.len() as u64;
    let projects = &status.waiting_project_files;
    let settings = status.pending_proposals > programs + u64::from(!projects.is_empty());
    match status.pending_proposals {
        0 => text.push_str("Nothing waits for an approval.\n"),
        1 => text.push_str("\n1 change waits:\n"),
        count => {
            let _ = writeln!(text, "\n{count} changes wait:");
        }
    }
    for program in &status.waiting_programs {
        line(
            text,
            &format!("{}: {}", name(&program.module_id), program.reason.message),
        );
    }
    if settings {
        line(
            text,
            &format!("Changed settings files. Look at the change with ck config plan, and approve it with ck config apply <digest>. If this computer can't ask you about the whole change, {WITHOUT_A_QUESTION_HERE}."),
        );
    }
    if !projects.is_empty() {
        line(
            text,
            &format!("Settings files of projects. Look at the change with ck config plan, and approve it with ck config apply <digest>. If this computer can't ask you about the whole change, {PROJECT_WITHOUT_A_QUESTION}."),
        );
        for file in projects {
            line(text, &format!("  {}: {}", name(&file.module_id), file.path));
        }
    }
    let held: Vec<_> = status
        .gated_modules
        .iter()
        .filter(|module| {
            !status
                .waiting_programs
                .iter()
                .any(|program| &program.module_id == *module)
        })
        .map(|module| name(module))
        .collect();
    if !held.is_empty() {
        text.push_str("\nWithout approved settings:\n");
        for module in held {
            line(text, &module);
        }
    }
    if !status.declaration_pending.is_empty() {
        text.push_str(if alfonso {
            "\nRunning with the settings approved last, because the new version's settings wait for an approval in Alfonso:\n"
        } else {
            "\nThese parts still use the last approved settings. Look at the new settings with ck config plan:\n"
        });
        for module in status.declaration_pending.keys() {
            line(text, &name(module));
        }
    }
    let after_restart: std::collections::BTreeSet<_> = status
        .approved_but_inactive
        .iter()
        .filter(|row| row["waiting_for"] == "daemon_restart")
        .filter_map(|row| row["module_id"].as_str())
        .map(name)
        .collect();
    if !after_restart.is_empty() {
        text.push_str("\nApproved, and used after the CortexKit service restarts:\n");
        for module in after_restart {
            line(text, &module);
        }
    }
}

/// Values that a module's new version would set differently or no longer
/// accepts, and lines of settings files that aren't used yet.
fn after_updates(status: &ConfigStatus, text: &mut String) {
    let mut heading = "\nSettings to look at after an update:\n";
    for (module, notes) in &status.setting_notes {
        for note in notes.iter().filter(|note| note.layer.is_none()) {
            text.push_str(std::mem::take(&mut heading));
            line(
                text,
                &format!("{}, {}: {}", name(module), note.path, note.message),
            );
        }
    }
}

/// Lines of settings files that this computer leaves out, the ones
/// with a limit first.
fn unused_lines(status: &ConfigStatus, text: &mut String) {
    let mut rows: Vec<_> = status
        .setting_notes
        .iter()
        .flat_map(|(module, notes)| notes.iter().map(move |note| (module, note)))
        .filter(|(_, note)| note.layer.is_some())
        .collect();
    if rows.is_empty() {
        return;
    }
    rows.sort_by_key(|(_, note)| !note.warning);
    let only_projects = rows
        .iter()
        .all(|(_, note)| note.layer == Some(subc_config::Layer::Project));
    text.push_str(if only_projects {
        "\nNot used from projects' settings files; the rest of each file counts:\n"
    } else {
        "\nNot used from settings files; the rest of each file counts:\n"
    });
    for (module, note) in rows {
        use subc_config::Layer;
        if matches!(note.layer, Some(Layer::User | Layer::Workspace)) {
            let file = match note.layer {
                Some(Layer::User) => format!("your {module}.jsonc file"),
                _ => match &note.workspace_id {
                    Some(id) => format!("the .cortexkit/{module}.jsonc file for workspace {id}"),
                    None => format!("a workspace's .cortexkit/{module}.jsonc file"),
                },
            };
            let warning = if note.warning { "Warning: " } else { "" };
            let message = if note.code == subc_control::config::left_out_codes::UNKNOWN {
                format!(
                    "This version of {} doesn't know {}, so it isn't used.",
                    display_name(module).map_or(module.as_str(), |name| name),
                    note.path
                )
            } else {
                note.message.clone()
            };
            let path = if note.path.is_empty()
                || note.code == subc_control::config::left_out_codes::UNKNOWN
            {
                String::new()
            } else {
                format!(", {}", note.path)
            };
            line(text, &format!("{warning}In {file}{path}: {message}"));
            continue;
        }
        let project = note.project_id.as_deref().unwrap_or("a project");
        let place = if note.path.is_empty() {
            String::new()
        } else {
            format!(", {}", note.path)
        };
        let warning = if note.warning { "Warning: " } else { "" };
        line(
            text,
            &format!(
                "{warning}{} in {project}{place}: {}",
                name(module),
                note.message
            ),
        );
    }
}

fn line(text: &mut String, content: &str) {
    let _ = writeln!(text, "  {}", terminal_safe_string(content));
}

pub(super) fn name(module: &str) -> String {
    display_name(module).map_or_else(|| module.to_owned(), |name| format!("{name} ({module})"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn reply(change: impl FnOnce(&mut Value)) -> Value {
        let mut status = serde_json::to_value(ConfigStatus::default()).unwrap();
        status["state"] = json!("stamped");
        change(&mut status);
        json!({"op":"config.status", "status":status})
    }

    #[test]
    fn config_status_names_unknown_user_and_workspace_settings_without_a_project() {
        let body = reply(|status| {
            status["setting_notes"] = json!({"aft":[
                {"path":"/later","code":"unknown","layer":"user","message":"This setting isn't used."},
                {"path":"/new","code":"unknown","layer":"workspace","workspace_id":"W","message":"This setting isn't used."}
            ]});
        });
        let shown = text(&body).unwrap();
        assert!(shown.contains("In your aft.jsonc file: This version of Agent Foundational Toolkit doesn't know /later, so it isn't used."), "{shown}");
        assert!(shown.contains("In the .cortexkit/aft.jsonc file for workspace W: This version of Agent Foundational Toolkit doesn't know /new, so it isn't used."), "{shown}");
    }

    #[test]
    fn config_status_names_each_waiting_change_in_words() {
        let shown = text(&reply(|status| {
            status["pending_proposals"] = json!(2);
            status["gated_modules"] = json!(["aft"]);
            status["waiting_programs"] = json!([{"module_id":"aft", "code":"needs_approval",
                "message":"Settings protection is on, and the program file isn't the approved one."}]);
        }))
        .unwrap();
        assert_eq!(
            shown,
            "Settings protection is on.\n\n2 changes wait:\n  Agent Foundational Toolkit (aft): Settings protection is on, and the program file isn't the approved one.\n  Changed settings files. Look at the change with ck config plan, and approve it with ck config apply <digest>. If this computer can't ask you about the whole change, make the change on the part's page in Alfonso, approve it on a paired phone, change fewer settings at a time, or take it back with ck config revert.\n\nEvery detail: ck config status --json\n"
        );
    }

    #[test]
    fn config_status_names_projects_files_that_wait() {
        let shown = text(&reply(|status| {
            status["pending_proposals"] = json!(1);
            status["waiting_project_files"] = json!([{"module_id":"aft", "project_id":"pj-1",
                "path":"/home/me/app/.cortexkit/aft.jsonc"}]);
        }))
        .unwrap();
        assert_eq!(
            shown,
            "Settings protection is on.\n\n1 change waits:\n  Settings files of projects. Look at the change with ck config plan, and approve it with ck config apply <digest>. If this computer can't ask you about the whole change, make the change on the part's page in Alfonso with the project selected, change fewer settings at a time, or take it back with ck config revert.\n    Agent Foundational Toolkit (aft): /home/me/app/.cortexkit/aft.jsonc\n\nEvery detail: ck config status --json\n"
        );
    }

    #[test]
    fn config_status_tells_where_to_review_new_settings() {
        let body = reply(|status| {
            status["declaration_pending"] = json!({"aft": {}});
        });
        let installed = text_for(&body, true).unwrap();
        assert!(
            installed
                .contains("wait for an approval in Alfonso:\n  Agent Foundational Toolkit (aft)\n"),
            "{installed}"
        );
        let terminal = text_for(&body, false).unwrap();
        assert!(terminal.contains("These parts still use the last approved settings. Look at the new settings with ck config plan:\n  Agent Foundational Toolkit (aft)\n"), "{terminal}");
        assert!(!terminal.contains("Alfonso"), "{terminal}");
    }

    #[test]
    fn config_status_shows_repeated_key_file_error_message() {
        let shown = text(&reply(|status| {
            status["file_errors"] = json!([{
                "module_id": "demo-module-xy",
                "code": "value_invalid",
                "message": "/providers/google stands twice; keep one of the two (second on line 7)",
                "path": "/config/cortexkit/demo-module-xy.jsonc"
            }]);
        }))
        .unwrap();
        assert!(shown.contains("Settings files with a problem:"), "{shown}");
        assert!(
            shown.contains(
                "demo-module-xy: CortexKit can't read /config/cortexkit/demo-module-xy.jsonc: /providers/google stands twice; keep one of the two (second on line 7).\n"
            ),
            "{shown}"
        );
        assert!(!shown.contains("unique keys and lossless"), "{shown}");
    }

    /// Also "…" reaches the person, which isn't ASCII.
    #[test]
    fn config_status_names_the_refused_setting_and_its_file() {
        let shown = text(&reply(|status| {
            status["file_errors"] = json!([{"module_id": "aft", "code": "value_invalid",
                "message": "aft: /semantic/api_key: {env:…} and {file:…} aren't filled in",
                "pointer": "/semantic/api_key", "path": "/srv/cortexkit/aft.jsonc"}]);
        }))
        .unwrap();
        assert!(
            shown.contains("\n  Agent Foundational Toolkit (aft): CortexKit doesn't accept `semantic.api_key` in /srv/cortexkit/aft.jsonc, because it doesn't fill in {env:…} or {file:…}.\n"),
            "{shown}"
        );
    }

    #[test]
    fn config_status_names_what_an_update_suggests() {
        let shown = text(&reply(|status| {
            status["setting_notes"] = json!({"aft": [{"path":"/limit", "code":"kept",
                "message":"Version 1.4 suggests 30 instead of 60."}]});
        }))
        .unwrap();
        assert_eq!(
            shown,
            "Settings protection is on.\nNothing waits for an approval.\n\nSettings to look at after an update:\n  Agent Foundational Toolkit (aft), /limit: Version 1.4 suggests 30 instead of 60.\n\nEvery detail: ck config status --json\n"
        );
    }

    #[test]
    fn config_status_says_since_when_protection_is_on() {
        let shown = text(&reply(|status| {
            status["approval"] = json!({"on": true, "since_ms": 1_798_148_400_000_u64});
        }))
        .unwrap();
        // The hour depends on where the test runs.
        let first = shown.lines().next().unwrap();
        assert!(
            first.starts_with("Settings protection is on since 2")
                && first.contains("December 2026, "),
            "{first}"
        );
        assert!(!shown.contains("stamp"), "{shown}");
    }

    /// Also with settings approval off. A limit that doesn't count comes first.
    #[test]
    fn config_status_names_what_isnt_used_of_a_projects_file() {
        let shown = text(&reply(|status| {
            status["state"] = json!("unstamped");
            status["setting_notes"] = json!({"aft": [
                {"path":"/later", "project_id":"pj-1", "layer":"project", "code":"unknown",
                    "message":"This version doesn't know this setting."},
                {"path":"/limit", "project_id":"pj-1", "layer":"project", "code":"invalid",
                    "warning":true, "message":"The value doesn't fit."},
                {"path":"", "project_id":"pj-1", "layer":"project", "code":"more",
                    "message":"3 more lines."}]});
        }))
        .unwrap();
        assert_eq!(
            shown,
            "Settings protection is off. CortexKit uses its settings files as they are.\n\nNot used from projects' settings files; the rest of each file counts:\n  Warning: Agent Foundational Toolkit (aft) in pj-1, /limit: The value doesn't fit.\n  Agent Foundational Toolkit (aft) in pj-1, /later: This version doesn't know this setting.\n  Agent Foundational Toolkit (aft) in pj-1: 3 more lines.\n\nEvery detail: ck config status --json\n"
        );
    }

    #[test]
    fn config_status_says_when_nothing_waits_and_when_approval_is_off_or_unreadable() {
        assert_eq!(
            text(&reply(|_| ())).unwrap(),
            "Settings protection is on.\nNothing waits for an approval.\n\nEvery detail: ck config status --json\n"
        );
        let off = text(&reply(|status| {
            status["state"] = json!("unstamped");
            status["pending_proposals"] = json!(1);
        }))
        .unwrap();
        assert!(off.starts_with("Settings protection is off."), "{off}");
        assert!(!off.contains("wait"), "{off}");
        let unreadable =
            text(&reply(|status| status["state"] = json!("store_unverified"))).unwrap();
        assert!(unreadable.contains("starts no modules"), "{unreadable}");
        assert!(text(&json!({"op":"config.status","status":{"later":true}})).is_none());
    }

    #[test]
    fn config_status_counts_waiting_approval_keys_without_names() {
        let status = |waiting| {
            reply(|status| {
                status["approvers"] = json!({"taken": 1, "waiting": waiting});
            })
        };
        assert!(text(&status(2)).unwrap().contains(
            "Approval keys waiting for permission: 2. See them with ck config approvers.\n"
        ));
        assert!(!text(&status(0)).unwrap().contains("Approval keys"));
    }
}
