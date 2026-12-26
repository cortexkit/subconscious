//! `ck config show <module>`: the settings in force, where each comes from,
//! and what the module's last update means for them.

use std::fmt::Write as _;

use subc_config::Layer;
use subc_control::config::{
    ConfigControlResponse as Response, ConfigSettingNote, ConfigShowReply, EARLIER_VERSION,
};

use subc_daemon::config_gate::settings_file_problem;

use super::{super::safety_cli::plain_text, *};

/// `None` when the reply isn't one this version can read.
pub(super) fn text(reply: &Value) -> Option<String> {
    let ConfigShowReply { show, notes, .. } = serde_json::from_value(reply.clone()).ok()?;
    let Response::Show {
        module_id,
        stamped,
        effective,
        sources,
        file_error,
        ..
    } = *show
    else {
        return None;
    };
    let mut text = format!("{}\n", super::status::name(&module_id));
    if !stamped {
        text.push_str(
            "Settings protection is off, so these come from the settings files as they are.\n",
        );
    }
    if let Some(error) = file_error {
        let problem = settings_file_problem(&module_id, &error);
        let _ = writeln!(text, "{}", plain_text(&problem));
    }
    let mut line = |indent: &str, content: &str| {
        let _ = writeln!(text, "{indent}{}", terminal_safe_string(content));
    };
    for note in notes.iter().filter(|note| note.path.is_empty()) {
        line("", &note.message);
    }
    let mut unused: Vec<&ConfigSettingNote> =
        notes.iter().filter(|note| !note.path.is_empty()).collect();
    for (path, layer) in &sources {
        let own: Vec<_> = unused
            .iter()
            .copied()
            .filter(|note| covers(&note.path, path))
            .collect();
        let kept = own
            .iter()
            .any(|note| note.source.as_deref() == Some(EARLIER_VERSION));
        let source = match layer {
            Layer::Default if kept => "kept from an earlier version",
            Layer::Default => "built in",
            Layer::Fleet => "all computers",
            Layer::User => "this computer",
            Layer::Workspace => "workspace",
            Layer::Project => "project",
            _ => "another place",
        };
        let value = effective
            .pointer(path)
            .map_or_else(|| "not set".to_owned(), Value::to_string);
        line("  ", &format!("{path} = {value} ({source})"));
        for note in own {
            line("      ", &note.message);
        }
        unused.retain(|note| !covers(&note.path, path));
    }
    if sources.is_empty() {
        line("  ", "No settings.");
    }
    for note in unused {
        line("  ", &format!("{} isn't set", note.path));
        line("      ", &note.message);
    }
    text.push_str("\nEvery detail: ck config show ");
    let _ = writeln!(text, "{} --json", terminal_safe_string(&module_id));
    Some(text)
}

fn covers(note: &str, path: &str) -> bool {
    path.strip_prefix(note)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sample is what the service answers after an update.
    #[test]
    fn config_show_names_what_an_update_did() {
        let sample = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../vectors/config-settings-v1/show-update.reply.json"
        ));
        let shown = text(&serde_json::from_str(sample).unwrap()).unwrap();
        assert_eq!(
            shown,
            "a\n  /interval = 60 (kept from an earlier version)\n      Version 1.4.0 suggests 30 instead of 60.\n  /language = \"en\" (built in)\n      New in version 1.4.0.\n  /proxy = \"\" (built in)\n      New in version 1.4.0.\n      Your settings file sets this, and the setting is new in version 1.4.0. The line isn't used until you approve it in Alfonso.\n  /threads = 4 (built in)\n      Version 1.4.0 doesn't accept 32 any more, so 4 applies.\n\nEvery detail: ck config show a --json\n"
        );
        assert!(text(&json!({"op":"config.show","later":true})).is_none());
    }

    #[test]
    fn config_show_names_the_refused_setting_and_its_file() {
        let shown = text(&json!({"op":"config.show","module_id":"aft","stamped":true,
            "base_generation":1,"effective":{},"sources":{},"layers":[],
            "file_error":{"code":"value_invalid","message":"aft: /format_on_edits",
                "path":"/srv/cortexkit/aft.jsonc","pointer":"/format_on_edits"}}))
        .unwrap();
        assert!(
            shown.contains(
                "\nCortexKit doesn't accept `format_on_edits` in /srv/cortexkit/aft.jsonc.\n"
            ),
            "{shown}"
        );
    }

    #[test]
    fn config_show_says_when_all_new_settings_wait() {
        let shown = text(&json!({"op":"config.show","module_id":"a","stamped":true,
            "base_generation":1,"effective":{},"sources":{},"layers":[],
            "notes":[{"path":"","code":"waiting","message":"They wait."},
                {"path":"/gone","code":"later","message":"A sentence."}]}))
        .unwrap();
        assert_eq!(
            shown,
            "a\nThey wait.\n  No settings.\n  /gone isn't set\n      A sentence.\n\nEvery detail: ck config show a --json\n"
        );
    }
}
