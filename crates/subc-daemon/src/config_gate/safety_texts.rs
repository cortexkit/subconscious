use std::collections::BTreeMap;

use subc_control::config::{
    ConfigSafetyLevelDifference, ConfigSafetyLevelEntry, ConfigSafetyLevelText, SafetyLevel,
};

use super::daemon_settings::DAEMON_SETTINGS_MODULE;

/// The text of each level, for a service with Settings protection on or off.
pub(super) fn texts(
    entries: &[ConfigSafetyLevelEntry],
    protected: bool,
) -> BTreeMap<SafetyLevel, ConfigSafetyLevelText> {
    SafetyLevel::ALL
        .into_iter()
        .zip(CARDS)
        .map(|(level, (sentence, nutshell, paths))| {
            let headline = paths
                .iter()
                .filter(|&&path| {
                    entries.iter().any(|entry| {
                        entry.module_id == DAEMON_SETTINGS_MODULE && entry.path == path
                    })
                })
                .map(|&path| {
                    ConfigSafetyLevelDifference::new(DAEMON_SETTINGS_MODULE.into(), path.into())
                })
                .collect();
            (
                level,
                ConfigSafetyLevelText::new(
                    in_state(sentence, protected).into(),
                    nutshell
                        .map(|line| in_state(line, protected).to_owned())
                        .into(),
                    headline,
                ),
            )
        })
        .collect()
}

fn in_state(line: &'static str, protected: bool) -> &'static str {
    WITHOUT_PROTECTION
        .iter()
        .find(|(promise, _)| !protected && *promise == line)
        .map_or(line, |(_, without)| without)
}

/// Say of the lines about settings changes that they need Settings protection.
/// Without it, every change of a settings file applies at once.
pub(super) fn qualify_settings_changes(entries: &mut [ConfigSafetyLevelEntry]) {
    for entry in entries {
        if entry.module_id != DAEMON_SETTINGS_MODULE || entry.path != "/settings_changes" {
            continue;
        }
        let levels = &mut entry.levels;
        for cell in [
            &mut levels.balanced,
            &mut levels.careful,
            &mut levels.locked,
        ]
        .into_iter()
        .flatten()
        {
            let mut line = cell.line.chars();
            if let Some(first) = line.next() {
                cell.line = format!(
                    "With settings protection on, {}{}",
                    first.to_lowercase(),
                    line.as_str()
                );
            }
        }
    }
}

type Card = (&'static str, [&'static str; 5], &'static [&'static str]);

pub(super) const DEFAULT_LEVEL: SafetyLevel = SafetyLevel::Balanced;

pub(super) const NEVER_CHANGES: [&str; 7] = [
    "Deleting backups, retiring a Fonso, a secret's first use, a bot's permissions, adding a device or a computer, and moving keys always ask you to verify it's you.",
    "Secrets and keys live only in the vault, never in a file.",
    "Only you answer an approval, and silence never approves anything.",
    "Backups are encrypted before they leave your computer.",
    "Fonsos post on GitHub as their own bot, never as you.",
    "Fonsos can't change CortexKit's settings with their file tools.",
    "A project can only tighten its own rules, never loosen them.",
];

/// Lines of the cards that hold only with Settings protection on, and what is
/// true without it.
const WITHOUT_PROTECTION: [(&str, &str); 6] = [
    (
        "You can change the level later in Settings. Lowering it asks you to verify it's you.",
        "You can change the level later in Settings. Without settings protection, any program of yours can change it, too.",
    ),
    (
        "Fonsos work freely in their own projects. Anything that widens what they can do asks you.",
        "Fonsos work freely in their own projects. When they need more than that, they ask you.",
    ),
    (
        "Anything that widens what they can do asks you first, in the Alfonso app.",
        "When they need more than that, they ask you first, in the Alfonso app.",
    ),
    (
        "Every settings change and every new project folder asks you.",
        "Every new project folder asks you.",
    ),
    (
        "Fonsos stay inside the project folder. Almost every change asks you.",
        "Fonsos stay inside the project folder. Almost every action asks you.",
    ),
    (
        "Almost every change asks you, even routine ones in the Alfonso app.",
        "Almost every action asks you, even routine ones in the Alfonso app.",
    ),
];

const CARDS: [Card; 4] = [
    (
        "You watch your Fonsos yourself and want almost no questions.",
        [
            "You watch your Fonsos yourself; they rarely ask you anything.",
            "Settings changes apply at once.",
            "One approval covers every website and app.",
            "Dangerous actions still ask you to verify it's you.",
            "You can change the level later in Settings. Raising it needs nothing.",
        ],
        &["/settings_changes"],
    ),
    (
        "Fonsos work freely in their own projects. Anything that widens what they can do asks you.",
        [
            "Fonsos work freely inside their own projects.",
            "No Fonso can read your passwords and keys.",
            "Anything that widens what they can do asks you first, in the Alfonso app.",
            "Dangerous actions also ask you to verify it's you.",
            "You can change the level later in Settings. Lowering it asks you to verify it's you.",
        ],
        &["/settings_changes"],
    ),
    (
        "You approve more of what Fonsos start.",
        [
            "Fonsos work in their own projects, and you approve more of what they start.",
            "No Fonso can read your passwords and keys.",
            "Every settings change and every new project folder asks you.",
            "Dangerous actions also ask you to verify it's you.",
            "You can change the level later in Settings. Lowering it asks you to verify it's you.",
        ],
        &["/settings_changes", "/confirm_update_undo"],
    ),
    (
        "Fonsos stay inside the project folder. Almost every change asks you.",
        [
            "Fonsos can write only inside the project folder.",
            "No Fonso can read your passwords and keys.",
            "Almost every change asks you, even routine ones in the Alfonso app.",
            "Dangerous actions are approved only in the Alfonso app, after you verify it's you.",
            "You can change the level later in Settings. Lowering it asks you to verify it's you.",
        ],
        &[
            "/settings_changes",
            "/routine_actions",
            "/screen_reader_actions",
            "/dangerous_from_terminal",
            "/confirm_module_control",
        ],
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_line_that_needs_protection_is_on_a_card() {
        for (promise, _) in WITHOUT_PROTECTION {
            assert!(
                CARDS.iter().any(|(sentence, nutshell, _)| {
                    *sentence == promise || nutshell.contains(&promise)
                }),
                "{promise}"
            );
        }
    }

    #[test]
    fn headline_contains_only_present_keys_in_card_order() {
        let entry = |module_id: &str, path: &str| {
            ConfigSafetyLevelEntry::new(
                module_id.into(),
                module_id.into(),
                path.into(),
                Default::default(),
                serde_json::Value::Null,
                vec![],
            )
        };
        let cards = texts(
            &[
                entry("daemon", "/confirm_module_control"),
                entry("sample", "/dangerous_from_terminal"),
                entry("daemon", "/settings_changes"),
            ],
            true,
        );
        assert_eq!(
            cards[&SafetyLevel::Locked].headline,
            [
                ConfigSafetyLevelDifference::new("daemon".into(), "/settings_changes".into()),
                ConfigSafetyLevelDifference::new("daemon".into(), "/confirm_module_control".into()),
            ]
        );
    }
}
