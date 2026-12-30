use std::{collections::BTreeMap, fmt::Write as _};

use subc_control::UpgradeChangelog;
use subc_core::setup::{self, SignedIndex};

use super::{super::terminal_safe_string, CheckUpdate};

pub(super) async fn read(
    index: &SignedIndex,
    updates: &[CheckUpdate],
) -> BTreeMap<String, UpgradeChangelog> {
    setup::upgrade_changelog::read(
        index,
        updates.iter().filter_map(|row| {
            Some((
                row.notes_component?,
                Some(row.from.as_str()),
                row.to.as_str(),
            ))
        }),
    )
    .await
}

pub(super) fn render(
    updates: &[CheckUpdate],
    mut notes: BTreeMap<String, UpgradeChangelog>,
    all: bool,
) -> String {
    if !all {
        return if notes.is_empty() {
            String::new()
        } else {
            "What's new: ck upgrade --check --changes\n".into()
        };
    }
    let mut text = String::new();
    for update in updates {
        let Some(notes) = update.notes_component.and_then(|id| notes.remove(id)) else {
            continue;
        };
        let _ = writeln!(text, "{}", terminal_safe_string(update.notes_name));
        for entry in notes.entries {
            let version = terminal_safe_string(&entry.version);
            if let Ok(date) = chrono::DateTime::parse_from_rfc3339(&entry.published_at) {
                let _ = writeln!(text, "{version} ({})", date.format("%-d %B %Y"));
            } else {
                let _ = writeln!(text, "{version}");
            }
            for line in entry.notes.split('\n') {
                let _ = writeln!(text, "  {}", terminal_safe_string(line));
            }
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrade_check_changes_requires_a_plain_check() {
        let parse = |args: &[&str]| {
            super::super::parse(
                &args
                    .iter()
                    .copied()
                    .map(std::ffi::OsString::from)
                    .collect::<Vec<_>>(),
            )
        };
        assert!(matches!(
            parse(&["--check", "--changes"]).unwrap(),
            super::super::Command::Upgrade { changes: true, .. }
        ));
        assert!(parse(&["--changes"]).is_err());
        assert!(parse(&["--check", "--changes", "--report"]).is_err());
    }

    #[test]
    fn upgrade_check_notes_are_safe_markdown_and_have_one_hint_unless_expanded() {
        let notes: UpgradeChangelog = serde_json::from_value(serde_json::json!({"entries": [
            {"version":"2.0.0", "published_at":"2026-12-30T12:15:00Z", "notes":"## Fixed\n\n- **Preserve** [links](https://example.test).\u{1b}[2J"},
            {"version":"1.0.0", "published_at":"2026-12-01T12:15:00Z", "notes":"- Keep `logs`."}
        ]}))
        .unwrap();
        let updates =
            [("core", "CortexKit"), ("insula", "Accounts")].map(|(id, name)| CheckUpdate {
                component: id,
                notes_component: Some(id),
                notes_name: name,
                target: id,
                module_id: None,
                from: "0.9.0".into(),
                to: "2.0.0".into(),
                reason: None,
            });
        let files = BTreeMap::from([("core".into(), notes.clone()), ("insula".into(), notes)]);
        assert_eq!(render(&updates, BTreeMap::new(), false), "");
        assert_eq!(
            render(&updates, files.clone(), false),
            "What's new: ck upgrade --check --changes\n"
        );
        let all = render(&updates, files, true);
        let versions = "2.0.0 (30 December 2026)\n  ## Fixed\n  \n  - **Preserve** [links](https://example.test).\\x1b[2J\n1.0.0 (1 December 2026)\n  - Keep `logs`.\n";
        assert_eq!(all, format!("CortexKit\n{versions}Accounts\n{versions}"));
    }
}
