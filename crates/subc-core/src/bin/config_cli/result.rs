use std::fmt::Write;

use serde_json::Value;
use subc_control::config::{ConfigPlanView, ConfigRevertFile, ConfigRevertFileStatus};

use super::{plan, terminal_safe_string, waiting_text, Request, RESTART_HINT, WHERE_IT_SHOWS};

pub(super) fn applied(reply: &Value) -> Option<String> {
    if let Some(message) = waiting_text(reply) {
        return Some(format!(
            "{} {WHERE_IT_SHOWS}\n",
            terminal_safe_string(message)
        ));
    }
    if reply["op"] != "config.apply" || reply["generation"].as_u64().is_none() {
        return Some(
            "CortexKit didn't report whether the change counts. Check with ck config status.\n"
                .into(),
        );
    }
    let result = match reply["restart_required"].as_bool() {
        Some(true) => RESTART_HINT,
        Some(false) => "The change counts now.",
        None => "Check when the change counts with ck config status.",
    };
    Some(format!("Approved. {result}\n"))
}

pub(super) fn reverted(reply: &Value) -> Option<String> {
    let Ok(files) = serde_json::from_value::<Vec<ConfigRevertFile>>(reply["files"].clone()) else {
        return Some("CortexKit didn't report which files it restored.\n".into());
    };
    if files.is_empty() {
        return Some("There were no files to restore.\n".into());
    }
    if files
        .iter()
        .all(|file| file.status == ConfigRevertFileStatus::Restored)
    {
        return Some("The files are back as you last approved them.\n".into());
    }
    let mut text = String::new();
    for file in files {
        let path = terminal_safe_string(&file.path);
        match file.status {
            ConfigRevertFileStatus::Restored => {
                let _ = writeln!(text, "Restored {path}.");
            }
            ConfigRevertFileStatus::Refused => {
                let _ = writeln!(text, "Couldn't restore {path}.");
                if let Some(message) = file.message {
                    let _ = writeln!(text, "  {}", terminal_safe_string(&message));
                }
            }
        }
    }
    Some(text)
}

pub(super) enum Prepared {
    Stamp,
    Unstamp,
    Rollback(u64),
}

impl Prepared {
    pub(super) fn from_request(request: &Request) -> Option<Self> {
        Some(match request {
            Request::Stamp {} => Self::Stamp,
            Request::Unstamp {} => Self::Unstamp,
            Request::Rollback { generation } => Self::Rollback(*generation),
            _ => return None,
        })
    }

    pub(super) fn text(&self, reply: &Value) -> String {
        let (purpose, args) = match self {
            Self::Stamp => ("turn Settings protection on", "stamp".into()),
            Self::Unstamp => ("turn Settings protection off", "unstamp".into()),
            Self::Rollback(n) => ("bring back earlier settings", format!("rollback {n}")),
        };
        let mut text = String::new();
        if let Ok(view) = serde_json::from_value::<ConfigPlanView>(reply["view"].clone()) {
            if view.nothing_to_approve {
                text.push_str("There is nothing to approve now.\n");
            } else {
                let _ = writeln!(
                    text,
                    "Prepared a plan to {purpose}. Nothing has changed yet."
                );
                if !view.refusals.is_empty() {
                    text.push_str("You can't approve this plan yet:\n");
                    for refusal in &view.refusals {
                        let _ = writeln!(text, "  {}", terminal_safe_string(&refusal.message));
                    }
                } else {
                    plan::settings_text(&mut text, &view, reply);
                    let _ = writeln!(
                        text,
                        "\nTo approve it: ck config apply {}",
                        view.digest.as_str()
                    );
                }
            }
        } else {
            text.push_str("CortexKit didn't report a plan you can approve.\n");
        }
        let _ = writeln!(text, "Every detail: ck config {args} --json");
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn config_results_apply_only_says_what_the_reply_knows() {
        let mut reply = json!({"op":"config.apply", "generation":3});
        assert_eq!(
            applied(&reply).unwrap(),
            "Approved. Check when the change counts with ck config status.\n"
        );
        reply["restart_required"] = json!(false);
        assert_eq!(
            applied(&reply).unwrap(),
            "Approved. The change counts now.\n"
        );
        reply["restart_required"] = json!(true);
        assert_eq!(
            applied(&reply).unwrap(),
            format!("Approved. {RESTART_HINT}\n")
        );
    }

    #[test]
    fn config_results_revert_distinguishes_empty_full_and_partial_restores() {
        let mut reply = json!({"op":"config.revert", "files":[]});
        assert_eq!(
            reverted(&reply).unwrap(),
            "There were no files to restore.\n"
        );
        reply["files"] = json!([{"path":"settings.jsonc", "status":"restored"}]);
        assert_eq!(
            reverted(&reply).unwrap(),
            "The files are back as you last approved them.\n"
        );
        reply["files"]
            .as_array_mut()
            .unwrap()
            .push(json!({"path":"other.jsonc", "status":"refused", "message":"The file moved."}));
        assert_eq!(
            reverted(&reply).unwrap(),
            "Restored settings.jsonc.\nCouldn't restore other.jsonc.\n  The file moved.\n"
        );
    }
}
