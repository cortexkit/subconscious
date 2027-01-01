//! What a setup left undone, in one place and in one wording: for setup's own last
//! part and its stream, and for `ck stack status`, which says it at any later time.

use serde::{ser::SerializeStruct, Serialize, Serializer};
use subc_control::operator_prompt::{OperatorPromptState, NO_POLKIT, ROOT_USER};

use super::{
    operator_prompt::Missing,
    presentation::{part_plain_name, OPERATOR_PROMPT},
    Component,
};

/// What people call setup's question whether it's them.
pub const VERIFY: &str = "Verify it's you";
pub const LIMITS: &str = "Limits for commands";
/// The vault asks for its password after each start of the computer.
pub const VAULT_LOCKED: &str = "Your vault is locked since this computer started.";
/// Where the app makes a recovery key, for a person who has the app.
pub const MAKE_RECOVERY_KEY: &str =
    "In Alfonso, open Sign-ins & keys to make one, or to use the one from your other computer.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LeftOver {
    /// Setup stopped in the middle, and nobody is working on it any more.
    CutOff,
    /// CortexKit is installed, and its vault isn't.
    NoVault,
    /// A part this installation needs was not installed or is missing from disk.
    MissingPart(Component),
    /// Setup found a release of Alfonso that this computer can use.
    NoAlfonso,
    VaultLocked,
    /// The vault reports a reason that can't be fixed by entering a password.
    VaultClosed(String),
    /// "Verify it's you" can't be asked, or not everywhere. See [`LeftOver::confirm`].
    Confirm(Missing),
    /// Other programs may look into a running one. `app`: Alfonso is on this
    /// computer and needs that to be off, too.
    Protection {
        app: bool,
    },
    /// A program is missing that keeps commands within their limits.
    Limits,
    /// Windows has no shell that keeps commands within their limits.
    PowerShell,
    SafetyLevel,
    /// Settings protection has never been on and setup can turn it on.
    SettingsProtection,
    RecoveryKey(RecoveryKey),
    /// Another device of the person added this computer with a code, and nobody has
    /// pressed Continue here. `by` is the name of that device, where the account
    /// program says it.
    ComputerAdded {
        by: Option<String>,
    },
    /// Local AI Engine runs but has no model for finding results by meaning.
    SearchModels,
    /// The embedding model works, but the ranking model is still missing.
    RankingModel,
}

/// Why this computer has no finished recovery key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecoveryKey {
    /// It keeps none, and none of the person's other computers does.
    Nowhere,
    /// Another computer keeps the key with this ID.
    Elsewhere(String),
    /// It keeps none, and another computer hasn't said yet whether it does.
    Unheard,
    ChangePending,
    Conflict,
}

impl LeftOver {
    /// `None` when neither setup nor the person can change it: a service that runs
    /// as root has no question that means anything.
    pub fn confirm(missing: Missing) -> Option<Self> {
        (missing.prompt.reason.as_deref() != Some(ROOT_USER)).then_some(Self::Confirm(missing))
    }

    /// The id that the setup stream uses for the same thing. More than one entry can
    /// have the same one.
    pub fn component(&self) -> &'static str {
        match self {
            Self::CutOff => Component::Core.label(),
            Self::NoVault | Self::VaultLocked | Self::VaultClosed(_) => {
                Component::Claustrum.label()
            }
            Self::NoAlfonso => Component::AlfonsoDesktop.label(),
            Self::MissingPart(component) => component.label(),
            Self::Confirm(_) | Self::Protection { .. } | Self::Limits | Self::PowerShell => {
                OPERATOR_PROMPT
            }
            Self::SafetyLevel => "safety_level",
            Self::SettingsProtection => "settings_protection",
            Self::RecoveryKey(_) => "recovery_key",
            Self::ComputerAdded { .. } => "computer_added",
            Self::SearchModels | Self::RankingModel => Component::Synapse.label(),
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::CutOff => part_plain_name(Component::Core),
            Self::NoVault | Self::VaultLocked | Self::VaultClosed(_) => {
                part_plain_name(Component::Claustrum)
            }
            Self::NoAlfonso => part_plain_name(Component::AlfonsoDesktop),
            Self::MissingPart(component) => part_plain_name(*component),
            Self::Confirm(_) => VERIFY,
            Self::Protection { app: true } => "Alfonso and saved keys",
            Self::Protection { app: false } => "Saved keys",
            Self::Limits => LIMITS,
            Self::PowerShell => "PowerShell 7",
            Self::SafetyLevel => "Safety level",
            Self::SettingsProtection => "Settings protection",
            Self::RecoveryKey(_) => "Recovery key",
            Self::ComputerAdded { .. } => "Adding this computer",
            Self::SearchModels | Self::RankingModel => part_plain_name(Component::Synapse),
        }
    }

    /// What doesn't work now, as a whole sentence that names no command.
    pub fn problem(&self) -> String {
        match self {
            Self::CutOff => "Setup was cut off before it was finished, so parts of CortexKit can be missing.",
            Self::NoVault => "The Credential Vault isn't set up yet, so your Fonsos can't sign in or use saved keys on this computer.",
            Self::NoAlfonso => "Alfonso isn't installed.",
            Self::MissingPart(component) => return format!("{} isn't installed.", part_plain_name(*component)),
            Self::VaultLocked => VAULT_LOCKED,
            Self::VaultClosed(summary) => return summary.clone(),
            Self::Confirm(missing) if missing.rule && missing.outdated => {
                "You can confirm things only at this computer's own screen, not from another computer."
            }
            Self::Confirm(missing)
                if !missing.rule
                    && missing.prompt.state == OperatorPromptState::PasswordMissing =>
            {
                "Your account on this computer has no password, so CortexKit can't check whether it's you."
            }
            Self::Confirm(_) => "CortexKit can't ask whether it's you on this computer, so nobody can confirm anything here.",
            Self::Protection { app } => return sentence(without_protection(*app)),
            Self::Limits => return sentence(WITHOUT_LIMITS),
            Self::PowerShell => "CortexKit can't keep your Fonsos' commands within their limits on this computer.",
            Self::SafetyLevel => "No safety level is chosen yet, so only each module's own settings limit what your Fonsos do.",
            Self::SettingsProtection => "Settings protection isn't on yet.",
            Self::RecoveryKey(RecoveryKey::ChangePending) => "A recovery key change isn't finished yet.",
            Self::RecoveryKey(RecoveryKey::Conflict) => "Your computers keep different recovery keys.",
            Self::RecoveryKey(_) => "This computer has no recovery key yet, which opens your vault again when the key kept on this computer is lost.",
            Self::ComputerAdded { by: Some(by) } => return format!("This computer was added to your account on {by}, and isn't used yet."),
            Self::ComputerAdded { by: None } => "This computer was added to your account, and isn't used yet.",
            Self::SearchModels => "Search works by exact words only, because the models that search by meaning aren't downloaded yet.",
            Self::RankingModel => "Search finds by meaning, but doesn't sort its results by a second model yet.",
        }
        .into()
    }

    /// Whether another `ck setup --stream` takes it up. Otherwise the person does
    /// it elsewhere, and [`text`](Self::text) says where.
    pub fn in_setup(&self) -> bool {
        match self {
            Self::Confirm(missing) => missing.rule,
            Self::VaultLocked
            | Self::VaultClosed(_)
            | Self::RecoveryKey(_)
            | Self::ComputerAdded { .. } => false,
            _ => true,
        }
    }

    /// Where the person does what setup doesn't take up, without a command.
    fn elsewhere(&self) -> Option<&'static str> {
        if self.in_setup() {
            return None;
        }
        Some(match self {
            Self::VaultLocked => {
                "Your Fonsos on this computer wait until you enter its password in a terminal."
            }
            Self::Confirm(missing) if missing.prompt.reason.as_deref() == Some(NO_POLKIT) => {
                "An administrator has to install the part of Linux that asks for passwords."
            }
            Self::Confirm(_) => "Set one in the system's settings, under Users.",
            Self::RecoveryKey(RecoveryKey::ChangePending) => {
                "Open Sign-ins & keys in Alfonso to see it."
            }
            Self::RecoveryKey(RecoveryKey::Conflict) => {
                "Open Sign-ins & keys in Alfonso to see which."
            }
            Self::RecoveryKey(_) => MAKE_RECOVERY_KEY,
            Self::ComputerAdded { .. } => "Open Computers in Alfonso and press Continue.",
            _ => return None,
        })
    }

    /// For an app: what doesn't work now, and where the person changes it if setup
    /// doesn't.
    pub fn text(&self) -> String {
        match self.elsewhere() {
            Some(elsewhere) => format!("{} {elsewhere}", self.problem()),
            None => self.problem(),
        }
    }

    /// The same for a terminal, with the command for what setup doesn't take up.
    fn terminal_line(&self) -> String {
        let how = match self {
            Self::VaultLocked => "Run `ck auth unlock`.".into(),
            Self::Confirm(missing) if !missing.rule => match missing.prompt.command() {
                Some(command) => format!("Run `{command}`, and choose a long one."),
                None => "An administrator has to install the package `polkitd` or `polkit`.".into(),
            },
            Self::RecoveryKey(RecoveryKey::Nowhere) => "Run `ck auth recovery-key create`.".into(),
            Self::RecoveryKey(RecoveryKey::Elsewhere(id)) => {
                format!("Run `ck auth recovery-key import --expect-id {id}`.")
            }
            Self::RecoveryKey(_) => "Run `ck auth status`.".into(),
            Self::ComputerAdded { .. } => "Run `ck setup join`.".into(),
            _ => return format!("- {}: {}", self.name(), self.problem()),
        };
        format!("- {}: {} {how}", self.name(), self.problem())
    }
}

impl Serialize for LeftOver {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut row = serializer.serialize_struct("LeftOver", 4)?;
        row.serialize_field("component", self.component())?;
        row.serialize_field("name", self.name())?;
        row.serialize_field("text", &self.text())?;
        row.serialize_field("in_setup", &self.in_setup())?;
        row.end()
    }
}

/// The block at the end of `ck stack status`. `None` when nothing is left.
pub fn terminal_block(left: &[LeftOver]) -> Option<String> {
    let in_setup = left.iter().filter(|item| item.in_setup()).count();
    let mut lines = vec!["Not finished yet:".to_owned()];
    lines.extend(left.iter().map(LeftOver::terminal_line));
    if in_setup > 0 {
        lines.push(if in_setup == left.len() {
            "To finish, run `ck setup`.".into()
        } else {
            "To finish the rest, run `ck setup`.".into()
        });
    }
    (!left.is_empty()).then(|| lines.join("\n"))
}

/// What doesn't work while other programs may look into a running one, as the end
/// of a sentence. The vault then keeps its keys from commands, and the service
/// doesn't recognize Alfonso.
pub fn without_protection(app: bool) -> &'static str {
    if app {
        "your Fonsos' commands can't use your saved keys, and Alfonso's window stays empty"
    } else {
        "your Fonsos' commands can't use your saved keys"
    }
}

/// The same for a computer without the program that keeps commands within their
/// limits.
pub const WITHOUT_LIMITS: &str = "a command that runs with limits can still use your SSH keys, and it can change CortexKit's own files";

/// The end of a sentence as a sentence of its own.
pub fn sentence(clause: &str) -> String {
    let mut letters = clause.chars();
    letters
        .next()
        .into_iter()
        .flat_map(char::to_uppercase)
        .chain(letters)
        .chain(['.'])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use subc_control::operator_prompt::OperatorPrompt;

    fn confirm(rule: bool, outdated: bool, prompt: OperatorPrompt) -> LeftOver {
        LeftOver::Confirm(Missing {
            rule,
            outdated,
            password_unknown: false,
            prompt,
        })
    }

    fn all() -> Vec<LeftOver> {
        vec![
            LeftOver::CutOff,
            LeftOver::NoVault,
            LeftOver::VaultLocked,
            confirm(true, false, OperatorPrompt::rule_missing()),
            confirm(true, true, OperatorPrompt::rule_outdated()),
            confirm(false, false, OperatorPrompt::password_missing("ada")),
            confirm(false, false, OperatorPrompt::no_polkit()),
            LeftOver::Protection { app: true },
            LeftOver::Protection { app: false },
            LeftOver::Limits,
            LeftOver::PowerShell,
            LeftOver::SafetyLevel,
            LeftOver::SettingsProtection,
            LeftOver::RecoveryKey(RecoveryKey::Nowhere),
            LeftOver::RecoveryKey(RecoveryKey::Elsewhere("ab".repeat(16))),
            LeftOver::RecoveryKey(RecoveryKey::Unheard),
            LeftOver::RecoveryKey(RecoveryKey::ChangePending),
            LeftOver::RecoveryKey(RecoveryKey::Conflict),
            LeftOver::ComputerAdded {
                by: Some("Studio".into()),
            },
            LeftOver::ComputerAdded { by: None },
            LeftOver::SearchModels,
            LeftOver::RankingModel,
        ]
    }

    /// An app shows the text beside a button of its own, to a person who doesn't
    /// know what Linux calls these things.
    #[test]
    fn the_texts_are_plain_sentences_without_a_command() {
        for item in all() {
            let text = item.text();
            assert!(text.ends_with('.') && !text.ends_with(".."), "{text}");
            assert!(text.starts_with(char::is_uppercase), "{text}");
            assert!(!text.contains(['`', '\n', '/', '_']), "{text}");
            assert!(text.chars().count() <= 300, "{text}");
            let words = format!(" {}", text.to_lowercase());
            for word in ["ptrace", "polkit", "bubblewrap", "yama", " ck ", "sudo"] {
                assert!(!words.contains(word), "{word}: {text}");
            }
            assert_eq!(item.elsewhere().is_some(), !item.in_setup(), "{text}");
        }
    }

    /// The vault can't be opened on another computer from a backup.
    #[test]
    fn a_missing_recovery_key_promises_nothing_for_a_lost_computer() {
        let text = LeftOver::RecoveryKey(RecoveryKey::Nowhere).problem();
        assert_eq!(text, "This computer has no recovery key yet, which opens your vault again when the key kept on this computer is lost.");
    }

    #[test]
    fn a_closed_vault_has_no_terminal_command_or_setup_action() {
        let summary = "The vault's key is missing.";
        let item = LeftOver::VaultClosed(summary.into());
        assert_eq!(item.text(), summary);
        assert_eq!(
            terminal_block(&[item]).as_deref(),
            Some("Not finished yet:\n- Credential Vault: The vault's key is missing.")
        );
    }

    #[test]
    fn the_terminal_names_a_command_for_what_setup_does_not_take_up() {
        for item in all() {
            let line = item.terminal_line();
            let names_a_step = line.contains('`');
            assert_eq!(names_a_step, !item.in_setup(), "{line}");
        }
        assert_eq!(terminal_block(&[]), None);
        let block = terminal_block(&[LeftOver::Protection { app: false }]).unwrap();
        assert_eq!(
            block,
            "Not finished yet:\n- Saved keys: Your Fonsos' commands can't use your saved keys.\nTo finish, run `ck setup`."
        );
        let mixed = terminal_block(&[LeftOver::VaultLocked, LeftOver::Limits]).unwrap();
        assert!(mixed.contains("Run `ck auth unlock`.\n"), "{mixed}");
        assert!(
            mixed.ends_with("To finish the rest, run `ck setup`."),
            "{mixed}"
        );
        let elsewhere = terminal_block(&[LeftOver::VaultLocked]).unwrap();
        assert!(!elsewhere.contains("ck setup"), "{elsewhere}");
    }

    #[test]
    fn both_reasons_stand_only_where_alfonso_is() {
        let with = LeftOver::Protection { app: true }.text();
        let without = LeftOver::Protection { app: false }.text();
        assert!(with.contains("saved keys") && with.contains("window stays empty"));
        assert_eq!(without, "Your Fonsos' commands can't use your saved keys.");
    }

    #[test]
    fn a_service_that_runs_as_root_is_nothing_to_finish() {
        let missing = |prompt| Missing {
            rule: false,
            outdated: false,
            password_unknown: false,
            prompt,
        };
        assert_eq!(
            LeftOver::confirm(missing(OperatorPrompt::root_user())),
            None
        );
        assert!(LeftOver::confirm(missing(OperatorPrompt::no_polkit())).is_some());
    }

    #[test]
    fn an_entry_has_its_four_members() {
        assert_eq!(
            serde_json::to_value(LeftOver::VaultLocked).unwrap(),
            serde_json::json!({
                "component": "claustrum",
                "name": "Credential Vault",
                "text": "Your vault is locked since this computer started. Your Fonsos on this computer wait until you enter its password in a terminal.",
                "in_setup": false,
            })
        );
    }
}
