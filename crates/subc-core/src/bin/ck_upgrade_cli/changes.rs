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

pub(super) fn render(notes: &UpgradeChangelog, all: bool) -> String {
    let mut text = String::new();
    let changes = notes
        .entries
        .iter()
        .flat_map(|entry| entry.changes.iter().map(|line| (&entry.version, line)));
    let limit = if all { usize::MAX } else { 3 };
    let mut more = 0;
    for (number, (version, line)) in changes.enumerate() {
        if number < limit {
            let _ = writeln!(
                text,
                "  - {}: {}",
                terminal_safe_string(version),
                terminal_safe_string(line)
            );
        } else {
            more += 1;
        }
    }
    if more > 0 {
        let _ = writeln!(
            text,
            "  … and {more} more. Run `ck upgrade --check --changes`."
        );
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
    fn upgrade_check_notes_are_safe_and_three_lines_unless_expanded() {
        let notes: UpgradeChangelog = serde_json::from_value(serde_json::json!({"entries": [
            {"version":"2.0.0", "changes":["Fix one.\u{1b}[2J", "Fix two."]},
            {"version":"1.0.0", "changes":["Fix three.", "Fix four."]}
        ]}))
        .unwrap();
        let short = render(&notes, false);
        assert_eq!(
            short
                .lines()
                .filter(|line| line.starts_with("  - "))
                .count(),
            3
        );
        assert!(short.contains("  - 1.0.0: Fix three."));
        assert!(!short.contains("Fix four."));
        assert!(short.contains("… and 1 more. Run `ck upgrade --check --changes`."));
        assert!(!short.contains('\u{1b}'));
        let all = render(&notes, true);
        assert!(all.ends_with("  - 1.0.0: Fix four.\n"));
        assert!(!all.contains('\u{1b}'));
        assert!(!all.contains("more"));
    }
}
