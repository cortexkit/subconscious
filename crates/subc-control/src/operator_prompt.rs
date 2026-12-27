//! Whether "Verify it's you" can be asked on the daemon's computer, and what a
//! person has to do if it can't. `server.describe` carries it.
//!
//! Every text about it that a person reads is written here, so that the service,
//! `ck`, setup and modules say the same. `message` is ready to be shown.

use serde::{Deserialize, Serialize};

use crate::ClientControlResponse;

/// The whole `server.describe` reply. It stays outside the exhaustive control
/// enums, whose `ServerDescribe` variant lacks `operator_prompt`.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ServerDescribeReply {
    /// A [`ClientControlResponse::ServerDescribe`].
    #[serde(flatten)]
    pub describe: ClientControlResponse,
    /// Whether "Verify it's you" can be asked on the daemon's computer. Absent
    /// from older daemons, and when it couldn't be read in time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator_prompt: Option<OperatorPrompt>,
    #[serde(flatten)]
    pub machine: crate::machine::MachineFacts,
}

impl ServerDescribeReply {
    pub fn new(describe: ClientControlResponse, operator_prompt: Option<OperatorPrompt>) -> Self {
        Self {
            describe,
            operator_prompt,
            machine: Default::default(),
        }
    }
}

/// Sets the check up on Linux. The texts below name it.
pub const SETUP_COMMAND: &str = "ck setup operator-prompt";

/// What a person reads when a request was refused because the check isn't set up.
pub const SETUP_REQUIRED_REFUSAL: &str =
    "Verify it's you isn't set up on this computer; run `ck setup operator-prompt`";
/// [`refusal_sentence`] for the `detail` of an error reply.
pub fn refusal_sentence_in(detail: Option<&serde_json::Value>) -> Option<&'static str> {
    refusal_sentence(detail?.get("reason")?.as_str()?)
}

/// What to say when somebody was asked and it wasn't confirmed. The system tells a
/// wrong password, a closed window and a "no" apart on none of the platforms, so
/// the sentence names all three.
pub const NOT_CONFIRMED: &str = "it wasn't confirmed that it's you (the question was declined or closed, or the password was wrong)";

/// What a person reads when a request was refused because nobody could be asked,
/// or because the right password didn't come. `reason` is the refusal's
/// `detail.reason`. `None` for all other reasons.
pub fn refusal_sentence(reason: &str) -> Option<&'static str> {
    match reason {
        "operator_prompt_setup_required" => Some(SETUP_REQUIRED_REFUSAL),
        ROOT_USER => Some(ROOT_USER_REFUSAL),
        ACCOUNT_WITHOUT_PASSWORD => Some(ACCOUNT_WITHOUT_PASSWORD_REFUSAL),
        NOT_AUTHENTICATED => Some(NOT_AUTHENTICATED_REFUSAL),
        "no_presence" if cfg!(target_os = "linux") => Some(NOWHERE_TO_ASK_REFUSAL),
        "no_presence" => Some(NO_PRESENCE_REFUSAL),
        "provider_stuck" => Some(EARLIER_QUESTION_REFUSAL),
        _ => None,
    }
}

/// The same when macOS or Windows can't show its prompt, for example while the
/// screen is locked.
pub const NO_PRESENCE_REFUSAL: &str = "this computer can't show the Verify it's you prompt";
/// The same while a question that ran out of time is still on the screen. Windows
/// lets no program close its password window, so only the person can.
pub const EARLIER_QUESTION_REFUSAL: &str =
    "an earlier Verify it's you question is still open on this computer's screen; cancel it there, then try again";
/// The same for a service that runs as root.
pub const ROOT_USER_REFUSAL: &str =
    "Verify it's you can't work while the CortexKit service runs as root; run the service as your own user";
/// The same for an account that has no password. macOS never refuses for it.
pub const ACCOUNT_WITHOUT_PASSWORD_REFUSAL: &str = if cfg!(target_os = "linux") {
    NO_PASSWORD_LINUX
} else {
    NO_PASSWORD_WINDOWS
};
/// `passwd` alone asks for the old password first, which such an account can't
/// answer. The shell writes the account's name.
const NO_PASSWORD_LINUX: &str =
    "this account has no password, and Verify it's you needs one; set one with `sudo passwd $USER`, and choose a long one: if this server allows logins with a password, it works there, too";
const NO_PASSWORD_WINDOWS: &str =
    "this account has no password, and Verify it's you needs one; set one in the system's settings, under Accounts > Sign-in options";
/// The same when Linux had neither a desktop window nor a terminal to ask in.
pub const NOWHERE_TO_ASK_REFUSAL: &str =
    "nothing here could ask whether it's you; type the command yourself in a terminal, or at this computer's desktop";

open_string_enum! {
    /// Whether a person can confirm something on this computer.
    OperatorPromptState {
        /// The check is set up, and the account has a password as far as anyone
        /// can tell. A command may still have no terminal to be asked in.
        Ready => "ready",
        /// Linux only: an administrator has to install the rule once.
        SetupRequired => "setup_required",
        /// Linux only: the account has no password that could be typed.
        PasswordMissing => "password_missing",
        /// The check can't work here at all.
        NotPossible => "not_possible",
    }
}

/// `reason` of [`OperatorPromptState::SetupRequired`]: there is no rule yet.
pub const RULE_MISSING: &str = "rule_missing";
/// `reason` of [`OperatorPromptState::SetupRequired`]: the rule of an earlier
/// version asks only at the computer's own screen, and nobody is logged in there.
pub const RULE_OUTDATED: &str = "rule_outdated";
/// `reason` of [`OperatorPromptState::NotPossible`]: polkit isn't there.
pub const NO_POLKIT: &str = "no_polkit";
/// `reason` of [`OperatorPromptState::NotPossible`]: the service runs as root.
pub const ROOT_USER: &str = "root_user";
/// `detail.reason` of a refusal: this account has no password, so nobody could
/// answer the question. On Linux it goes with [`OperatorPromptState::PasswordMissing`],
/// and nobody was asked. Windows says it only after the person tried.
pub const ACCOUNT_WITHOUT_PASSWORD: &str = "account_without_password";

/// `detail.reason` of an `operator_declined` refusal: the question ended without
/// the right password, and Linux didn't say that the person closed it. It isn't
/// a "no" and doesn't count toward the declines after which nobody is asked for
/// ten minutes.
pub const NOT_AUTHENTICATED: &str = "not_authenticated";
pub const NOT_AUTHENTICATED_REFUSAL: &str = "the password was wrong, or the question was closed";

/// Reading it asks nobody.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
pub struct OperatorPrompt {
    pub state: OperatorPromptState,
    /// Which case of `state` it is, for programs. Open: more can follow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Finished sentences for the person, with the account's real name.
    pub message: String,
}

impl OperatorPrompt {
    fn new(state: OperatorPromptState, reason: Option<&str>, message: String) -> Self {
        Self {
            state,
            reason: reason.map(str::to_owned),
            message,
        }
    }

    /// The command that helps, if a single one does. `message` names it, too.
    pub fn command(&self) -> Option<&str> {
        matches!(
            self.state,
            OperatorPromptState::SetupRequired | OperatorPromptState::PasswordMissing
        )
        .then(|| self.message.split('`').nth(1))
        .flatten()
    }

    pub fn ready() -> Self {
        Self::new(
            OperatorPromptState::Ready,
            None,
            "Verify it's you works on this computer.".into(),
        )
    }

    pub fn rule_missing() -> Self {
        Self::new(
            OperatorPromptState::SetupRequired,
            Some(RULE_MISSING),
            format!("CortexKit can't ask whether it's you yet. Set it up with `{SETUP_COMMAND}`. It needs your administrator password once."),
        )
    }

    pub fn rule_outdated() -> Self {
        Self::new(
            OperatorPromptState::SetupRequired,
            Some(RULE_OUTDATED),
            format!("CortexKit can ask whether it's you only at this computer's own screen. Run `{SETUP_COMMAND}` to be asked over SSH, too. It needs your administrator password once."),
        )
    }

    pub fn password_missing(account: &str) -> Self {
        Self::new(
            OperatorPromptState::PasswordMissing,
            None,
            format!("This account has no password, so CortexKit can't check whether it's you. Set one with `sudo passwd {account}`, then run `{SETUP_COMMAND}`. Choose a long password: if this server allows logins with a password, it works there, too."),
        )
    }

    pub fn no_polkit() -> Self {
        Self::new(
            OperatorPromptState::NotPossible,
            Some(NO_POLKIT),
            format!("CortexKit can't ask whether it's you, because polkit isn't running on this computer. Install it (the package is called `polkitd` or `polkit`), then run `{SETUP_COMMAND}`."),
        )
    }

    pub fn root_user() -> Self {
        Self::new(
            OperatorPromptState::NotPossible,
            Some(ROOT_USER),
            "CortexKit runs as root here, and for root the system would say yes without asking. Run it with your own account to confirm things.".into(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_that_helps_is_the_one_in_the_message() {
        for (prompt, command) in [
            (OperatorPrompt::rule_missing(), Some(SETUP_COMMAND)),
            (OperatorPrompt::rule_outdated(), Some(SETUP_COMMAND)),
            (
                OperatorPrompt::password_missing("ada"),
                Some("sudo passwd ada"),
            ),
            (OperatorPrompt::no_polkit(), None),
            (OperatorPrompt::root_user(), None),
            (OperatorPrompt::ready(), None),
        ] {
            assert_eq!(prompt.command(), command, "{}", prompt.message);
        }
    }

    #[test]
    fn refusals_that_setup_can_change_say_what_to_do() {
        assert!(refusal_sentence("operator_prompt_setup_required")
            .unwrap()
            .contains(SETUP_COMMAND));
        assert!(refusal_sentence("root_user").is_some());
        assert_eq!(
            refusal_sentence("account_without_password"),
            Some(ACCOUNT_WITHOUT_PASSWORD_REFUSAL)
        );
        assert_eq!(
            ACCOUNT_WITHOUT_PASSWORD_REFUSAL.contains("sudo passwd"),
            cfg!(target_os = "linux")
        );
        for (sentence, remedy) in [
            (NO_PASSWORD_LINUX, "`sudo passwd $USER`"),
            (NO_PASSWORD_WINDOWS, "the system's settings"),
        ] {
            assert!(sentence.starts_with("this account has no password"));
            assert!(sentence.contains("Verify it's you needs one"));
            assert!(sentence.contains(remedy), "{sentence}");
            // Every caller goes on after it, and most print it on one line.
            assert!(!sentence.ends_with('.') && !sentence.contains('\n'));
        }
        assert_eq!(
            refusal_sentence("no_presence")
                .unwrap()
                .contains("terminal"),
            cfg!(target_os = "linux")
        );
        assert_eq!(
            refusal_sentence("not_authenticated"),
            Some("the password was wrong, or the question was closed")
        );
        assert_eq!(refusal_sentence("queue_full"), None);
        assert_eq!(
            refusal_sentence("provider_stuck"),
            Some("an earlier Verify it's you question is still open on this computer's screen; cancel it there, then try again")
        );
    }
}
