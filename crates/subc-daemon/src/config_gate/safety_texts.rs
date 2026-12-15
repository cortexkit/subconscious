use std::collections::BTreeMap;

use subc_control::config::{
    ConfigSafetyLevelDifference, ConfigSafetyLevelEntry, ConfigSafetyLevelText, SafetyLevel,
};

use super::daemon_settings::DAEMON_SETTINGS_MODULE;

pub(super) fn texts(
    entries: &[ConfigSafetyLevelEntry],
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
                    sentence.into(),
                    nutshell.map(String::from).into(),
                    headline,
                ),
            )
        })
        .collect()
}

type Card = (&'static str, [&'static str; 5], &'static [&'static str]);

pub(super) const DEFAULT_LEVEL: SafetyLevel = SafetyLevel::Balanced;

pub(super) const NEVER_CHANGES: [&str; 7] = [
    "Deleting backups, retiring an agent, a secret's first use, a bot's permissions, adding a device or a computer, and moving keys always need Approve in Alfonso.",
    "Secrets and keys live only in the vault, never in a file.",
    "Only you answer an approval, and silence never approves anything.",
    "Backups are encrypted before they leave your computer.",
    "Agents post on GitHub as their own bot, never as you.",
    "Agents' file tools can't change CortexKit's settings files.",
    "A project can only tighten its own rules, never loosen them.",
];

const CARDS: [Card; 4] = [
    (
        "You watch your agents yourself and want almost no questions.",
        [
            "You watch your agents yourself; they rarely ask you anything.",
            "Settings changes apply at once.",
            "One approval covers every website and app.",
            "Dangerous actions still ask for Touch ID, Windows Hello or your password.",
            "You can change the level later in Settings. Raising it needs nothing.",
        ],
        &["/settings_changes"],
    ),
    (
        "Agents work freely in their own projects. Anything that widens what they can do asks you.",
        [
            "Agents work freely inside their own projects.",
            "No agent can read your passwords and keys.",
            "Anything that widens what they can do asks you first, in the Alfonso app.",
            "Dangerous actions also ask for Touch ID, Windows Hello or your password.",
            "You can change the level later in Settings. Lowering it asks for your check.",
        ],
        &["/settings_changes"],
    ),
    (
        "You approve more of what agents start.",
        [
            "Agents work in their own projects, and you approve more of what they start.",
            "No agent can read your passwords and keys.",
            "Every settings change and every new project folder asks you.",
            "Dangerous actions also ask for Touch ID, Windows Hello or your password.",
            "You can change the level later in Settings. Lowering it asks for your check.",
        ],
        &["/settings_changes", "/confirm_update_undo"],
    ),
    (
        "Agents stay inside the project folder. Almost every change asks you.",
        [
            "Agents can write only inside the project folder.",
            "No agent can read your passwords and keys.",
            "Almost every change asks you, even routine ones in the Alfonso app.",
            "Dangerous actions are approved only in the Alfonso app, with Touch ID, Windows Hello or your password.",
            "You can change the level later in Settings. Lowering it asks for your check.",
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
        let cards = texts(&[
            entry("daemon", "/confirm_module_control"),
            entry("sample", "/dangerous_from_terminal"),
            entry("daemon", "/settings_changes"),
        ]);
        assert_eq!(
            cards[&SafetyLevel::Locked].headline,
            [
                ConfigSafetyLevelDifference::new("daemon".into(), "/settings_changes".into()),
                ConfigSafetyLevelDifference::new("daemon".into(), "/confirm_module_control".into()),
            ]
        );
    }
}
