//! `ck config status` for a person. `--json` keeps every member of the reply.

use std::fmt::Write;

use serde_json::Value;
use subc_control::config::ConfigStatus;
use subc_daemon::cortexkit_modules::display_name;

use super::terminal_safe_string;

/// `None` when the reply isn't one this version can read; the caller then
/// prints it as it is.
pub(super) fn text(reply: &Value) -> Option<String> {
    let status: ConfigStatus = serde_json::from_value(reply.get("status")?.clone()).ok()?;
    let mut text = String::new();
    let on = match status.state.as_str() {
        "stamped" => {
            text.push_str("Settings approval is on.\n");
            true
        }
        "unstamped" => {
            text.push_str(
                "Settings approval is off. CortexKit uses its settings files as they are.\n",
            );
            false
        }
        _ => {
            text.push_str(
                "CortexKit can't read its approved settings, so it starts no modules. Approve the settings again in Alfonso, or turn settings approval off with ck config unstamp.\n",
            );
            false
        }
    };
    if on {
        waiting(&status, &mut text);
        after_updates(&status, &mut text);
    }
    if !status.file_errors.is_empty() {
        text.push_str("\nSettings files with a problem:\n");
        for row in &status.file_errors {
            line(
                &mut text,
                &format!("{}: {}", name(&row.module_id), row.error.message),
            );
        }
    }
    text.push_str("\nEvery detail: ck config status --json\n");
    Some(text)
}

fn waiting(status: &ConfigStatus, text: &mut String) {
    let programs = status.waiting_programs.len() as u64;
    let settings = status.pending_proposals > programs;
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
            "Changed settings files. Review them in Alfonso, or with ck config plan.",
        );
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
        text.push_str("\nRunning with the settings approved last, because the new version's settings wait for an approval in Alfonso:\n");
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
    if status.setting_notes.is_empty() {
        return;
    }
    text.push_str("\nSettings to look at after an update:\n");
    for (module, notes) in &status.setting_notes {
        for note in notes {
            line(
                text,
                &format!("{}, {}: {}", name(module), note.path, note.message),
            );
        }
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
    fn config_status_names_each_waiting_change_in_words() {
        let shown = text(&reply(|status| {
            status["pending_proposals"] = json!(2);
            status["gated_modules"] = json!(["aft"]);
            status["waiting_programs"] = json!([{"module_id":"aft", "code":"needs_approval",
                "message":"Settings approval is on, and the program file isn't the approved one."}]);
        }))
        .unwrap();
        assert_eq!(
            shown,
            "Settings approval is on.\n\n2 changes wait:\n  Agent Foundational Toolkit (aft): Settings approval is on, and the program file isn't the approved one.\n  Changed settings files. Review them in Alfonso, or with ck config plan.\n\nEvery detail: ck config status --json\n"
        );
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
                "demo-module-xy: /providers/google stands twice; keep one of the two (second on line 7)"
            ),
            "{shown}"
        );
        assert!(!shown.contains("unique keys and lossless"), "{shown}");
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
            "Settings approval is on.\nNothing waits for an approval.\n\nSettings to look at after an update:\n  Agent Foundational Toolkit (aft), /limit: Version 1.4 suggests 30 instead of 60.\n\nEvery detail: ck config status --json\n"
        );
    }

    #[test]
    fn config_status_says_when_nothing_waits_and_when_approval_is_off_or_unreadable() {
        assert_eq!(
            text(&reply(|_| ())).unwrap(),
            "Settings approval is on.\nNothing waits for an approval.\n\nEvery detail: ck config status --json\n"
        );
        let off = text(&reply(|status| {
            status["state"] = json!("unstamped");
            status["pending_proposals"] = json!(1);
        }))
        .unwrap();
        assert!(off.starts_with("Settings approval is off."), "{off}");
        assert!(!off.contains("wait"), "{off}");
        let unreadable =
            text(&reply(|status| status["state"] = json!("store_unverified"))).unwrap();
        assert!(unreadable.contains("starts no modules"), "{unreadable}");
        assert!(text(&json!({"op":"config.status","status":{"later":true}})).is_none());
    }
}
