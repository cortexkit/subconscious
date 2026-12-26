//! The vault's password, on the way from the person to `ck auth`.
//!
//! On Linux the vault's own key is locked with a password when neither the
//! desktop's keyring nor the system can keep it. The vault chooses that; setup
//! only asks, and hands the answer over through a pipe. The password is never
//! an argument, an environment variable or a line in a log.

use std::{
    io::{self, Read, Write},
    path::Path,
    process::{Command, ExitStatus, Stdio},
    sync::Arc,
};

use ck_ui::setup::{Password, PasswordForm, Question, PASSWORD_WRONG};
use serde_json::Value;

use super::fresh_start::FreshStart;

/// `ck auth bootstrap` found nothing but a password to lock the vault's key with.
pub const NEEDS_PASSWORD: i32 = 50;
/// The password for a new vault has fewer than 12 characters.
pub const TOO_SHORT: i32 = 51;
/// `ck auth unlock` was given the wrong password.
pub const WRONG_PASSWORD: i32 = 52;
/// `ck auth bootstrap --replace-empty` found something in the vault and changed
/// nothing.
const HOLDS_SOMETHING: i32 = 53;

/// The failure of the vault's step when a new vault needs a password and nobody
/// chose one.
pub(super) const NEW_VAULT_NEEDS_PASSWORD: &str = "the new vault needs a password";
/// The failure of the vault's step when a vault from an earlier installation
/// stayed locked.
pub(super) const KEPT_VAULT_LOCKED: &str =
    "the vault from the earlier installation is still locked";

pub(super) const PASSWORD_ARG: &str = "--password-stdin";

/// Asks the person at this run's terminal. `None` when the question can't be
/// answered any more, for example after Ctrl-C.
pub type PasswordPrompt = Arc<dyn Fn(PasswordForm) -> Option<Password> + Send + Sync>;

/// Asks the person at this run's terminal to pick a choice. `None` when they
/// left the question without an answer.
pub type QuestionPrompt = Arc<dyn Fn(Question) -> Option<usize> + Send + Sync>;

/// Said instead of [`offer_to_start_again`] where a new vault would be left
/// without the keys and permissions that only a whole setup gives it.
pub const START_AGAIN_IN_SETUP: &str =
    "Forgot it? Run `ck setup`. There you can start again with an empty vault.";

const START_AGAIN: usize = 1;

/// Said where a person without a password and without a recovery key can do
/// nothing: `ck setup` asks them [`what_helps`].
pub const FRESH_START_IN_SETUP: &str =
    "No recovery key? Run `ck setup` in a terminal. There you can start from the beginning.";

/// What a person without a recovery key has to know before they need one.
pub const WITHOUT_RECOVERY_KEY: &str =
    "If you forget your password, everything saved in CortexKit on this computer is lost.";

#[doc(hidden)]
pub const PASSWORD_NEEDED: &str = "password_needed";

/// What to show for a closed vault that doesn't ask for a password.
#[doc(hidden)]
pub fn closed_summary(reason: &str, summary: Option<&str>) -> String {
    summary.map_or_else(
        || format!("The Credential Vault is closed on this computer ({reason})."),
        str::to_owned,
    )
}

/// What a person does after a wrong password for a vault that holds something.
#[derive(Debug, PartialEq, Eq)]
pub enum Helps {
    EnterAgain,
    RecoveryKey,
    /// They have neither, and they agreed on the page that says what they lose.
    FreshStart(FreshStart),
}

/// Whether the vault's key is locked with a password. `false` also for a vault
/// that doesn't say.
pub fn has_password(key_status: Option<&Value>) -> bool {
    key_status.is_some_and(|status| status["key_source"] == "password")
}

/// Whether the vault says that nothing in it can come from a person. An older
/// vault doesn't say, and then it may hold something.
pub fn never_used(key_status: Option<&Value>) -> bool {
    key_status.is_some_and(|status| status["never_used"] == true)
}

/// Whether the vault's key can be read now.
pub fn is_open(key_status: Option<&Value>) -> bool {
    key_status.is_some_and(|status| status["open"] == true)
}

/// Asks, after a wrong password for a vault that was never used, whether to
/// start again with an empty one. Everything but a clear yes is a no.
pub fn offer_to_start_again(ask: &QuestionPrompt) -> bool {
    ask(Question::paragraphs(
        PASSWORD_WRONG,
        &["Forgot it? Start again with an empty vault. Nothing is lost: this one was never used."],
        &[
            "Enter the password again",
            "Start again with an empty vault",
        ],
    )) == Some(START_AGAIN)
}

/// Asks, after a wrong password for a vault that holds something, how to go on.
/// `plan` names the folder for the old data. Only the last choice of the first
/// page and then the last one of the second lead to a fresh start.
pub fn what_helps(ask: &QuestionPrompt, plan: impl Fn() -> Result<FreshStart, String>) -> Helps {
    const RECOVERY_KEY: usize = 1;
    const NEITHER: usize = 2;
    const BEGIN: usize = 1;

    loop {
        match ask(Question::paragraphs(
            PASSWORD_WRONG,
            &["Your vault stays locked until you enter its password or use your recovery key."],
            &[
                "Enter the password again",
                "Open it with the recovery key",
                "I have neither: start from the beginning",
            ],
        )) {
            Some(RECOVERY_KEY) => return Helps::RecoveryKey,
            Some(NEITHER) => {}
            _ => return Helps::EnterAgain,
        }
        let fresh_start = match plan() {
            Ok(fresh_start) => fresh_start,
            Err(error) => {
                super::presentation::log(format!("no fresh start: {error}"));
                return Helps::EnterAgain;
            }
        };
        match ask(before_a_fresh_start(
            fresh_start.moves_to(),
            fresh_start.account_moves_to(),
        )) {
            Some(BEGIN) => return Helps::FreshStart(fresh_start),
            Some(_) => {}
            None => return Helps::EnterAgain,
        }
    }
}

/// The page that says what stays behind. `account` is where the folder with the
/// sign-in to the CortexKit account goes, if there is one.
#[doc(hidden)]
pub fn before_a_fresh_start(moves_to: &Path, account: Option<&Path>) -> Question {
    let account = account.map_or_else(String::new, |to| {
        format!(
            " and the one with your account's sign-in to {}",
            to.display()
        )
    });
    Question::paragraphs(
        "Start from the beginning?",
        &[
            "All sign-ins, saved keys, chats and memories of CortexKit on this computer stay behind in the old folder and can't be opened without the password.",
            &format!(
                "Nothing is deleted: the folder moves to {}{account}",
                moves_to.display()
            ),
            "Setup then starts from the beginning. After that, connect this computer with your phone and your other computers again.",
        ],
        &["Go back", "Start from the beginning"],
    )
}

/// What helps with a forgotten password while setup's own step waits for it.
/// The vault doesn't run then, and its program is gone again once setup ends.
pub(super) fn recovery_while_setup_waits(vault: &Path) -> Vec<String> {
    vec![
        "Forgot it? You need your recovery key. Run this in another terminal while Setup waits here:"
            .into(),
        format!("  {}", recover_command(vault)),
    ]
}

/// What helps with a forgotten password of an installed vault that runs.
/// `waiting` while the question for the password is still there.
pub fn recovery_of_running_vault(vault: &Path, waiting: bool) -> Vec<String> {
    let how = if waiting {
        "In another terminal, run:"
    } else {
        "Run:"
    };
    vec![
        format!("Forgot it? You need your recovery key. {how}"),
        "  ck module stop claustrum".into(),
        format!("  {}", recover_command(vault)),
        "  ck module start claustrum".into(),
    ]
}

fn recover_command(vault: &Path) -> String {
    let shown = super::components::display_home_path(vault);
    let plain = |letter: char| letter.is_alphanumeric() || "/._-".contains(letter);
    let folder = if shown.strip_prefix('~').unwrap_or(&shown).chars().all(plain) {
        shown
    } else {
        // A shell doesn't put the home folder in place of a quoted `~`.
        format!("'{}'", vault.to_string_lossy().replace('\'', r"'\''"))
    };
    format!("ck auth recover --data-dir {folder}")
}

/// What `ck auth bootstrap --replace-empty` did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Replaced {
    /// There is a new vault. The old one is in a folder beside it.
    Yes,
    /// The vault holds something, and nothing was changed.
    HoldsSomething,
    /// The new password is too short, and nothing was changed.
    TooShort,
}

/// Moves a vault that was never used aside and makes a new one with `password`.
/// The vault must not run. `ck auth` checks again that nothing in the vault can
/// come from a person, and refuses otherwise.
pub fn replace_empty(auth: &Path, password: &Password) -> Result<Replaced, String> {
    let mut command = super::apply::auth_bootstrap_command(auth);
    command.args(["--replace-empty", PASSWORD_ARG]);
    super::presentation::log(format!(
        "$ {} bootstrap --replace-empty {PASSWORD_ARG}",
        auth.display()
    ));
    let (status, said) = pass_password(&mut command, password, Stdio::piped())
        .map_err(|error| format!("could not run ck auth bootstrap: {error}"))?;
    match status.code() {
        Some(0) => {
            if let Some(line) = old_vault_line(&said, password) {
                super::presentation::log(line);
            }
            Ok(Replaced::Yes)
        }
        Some(HOLDS_SOMETHING) => Ok(Replaced::HoldsSomething),
        Some(TOO_SHORT) => Ok(Replaced::TooShort),
        _ => Err(format!(
            "ck auth bootstrap --replace-empty failed with {status}"
        )),
    }
}

/// The line that names the old vault's folder. Everything else that the program
/// says is dropped, because it could repeat the password.
fn old_vault_line<'a>(said: &'a [u8], password: &Password) -> Option<&'a str> {
    let password = std::str::from_utf8(password.as_bytes()).ok()?;
    std::str::from_utf8(said).ok()?.lines().find(|line| {
        line.starts_with("The empty vault that was here is now in ") && !line.contains(password)
    })
}

/// What `ck auth bootstrap` would do, from its `--check --json`.
#[derive(Debug, serde::Deserialize)]
pub(super) struct BootstrapCheck {
    key_source: String,
    pub(super) existing: bool,
}

impl BootstrapCheck {
    /// `None` when the answer can't be used, for example from an older vault.
    pub(super) fn read(output: &str) -> Option<Self> {
        serde_json::from_str(output).ok()
    }

    pub(super) fn is_password(&self) -> bool {
        self.key_source == "password"
    }
}

/// Runs `command` with the password as the one line of its standard input.
/// Nothing the command prints is kept, because a program that repeats its input
/// by mistake must not bring the password into the setup log.
pub fn run_with_password(command: &mut Command, password: &Password) -> io::Result<ExitStatus> {
    pass_password(command, password, Stdio::null()).map(|(status, _)| status)
}

/// Returns the exit status and, if `stderr` is a pipe, what came through it.
fn pass_password(
    command: &mut Command,
    password: &Password,
    stderr: Stdio,
) -> io::Result<(ExitStatus, Vec<u8>)> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()?;
    let mut input = child.stdin.take().expect("the input is a pipe");
    // A password is far smaller than a pipe's buffer, so this can't wait for a
    // program that writes before it reads.
    let written = input
        .write_all(password.as_bytes())
        .and_then(|()| input.write_all(b"\n"));
    drop(input);
    let mut said = Vec::new();
    let heard = match child.stderr.take() {
        Some(mut stderr) => stderr.read_to_end(&mut said),
        None => Ok(0),
    };
    let status = child.wait()?;
    heard?;
    // A program that refuses early may leave the pipe unread. Its exit code
    // says more than the broken pipe.
    if status.success() {
        written?;
    }
    Ok((status, said))
}

/// Whether the module needs what the vault keeps, so that it can't work before a
/// locked vault is opened.
pub fn waits_for_vault(module: &str) -> bool {
    use super::{apply::vault::component_grants, components::component_needs, model::Component};

    // The message bus signs with the vault's keys. Setup installs it with the
    // CortexKit service, so no `Component` stands for it. Automations reads no key,
    // but hears its events over the bus.
    ["ckbus", "basal"].contains(&module)
        || Component::ALL.into_iter().any(|component| {
            component.module_id() == Some(module)
                && (component == Component::Claustrum
                    || component_needs(component).contains(&Component::Claustrum)
                    || !component_grants(component).is_empty())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn password(text: &str) -> Password {
        let mut form = PasswordForm::unlock_vault();
        form.paste(text);
        form.into_password()
    }

    #[test]
    fn only_a_clear_true_says_that_a_vault_was_never_used() {
        assert!(never_used(Some(&json!({"never_used": true}))));
        for status in [
            json!({"never_used": false}),
            json!({"key_source": "password", "open": false}),
            json!({"never_used": "true"}),
            json!({"never_used": 1}),
            json!({"never_used": null}),
            json!("never_used"),
        ] {
            assert!(!never_used(Some(&status)), "{status}");
        }
        assert!(!never_used(None));
    }

    #[test]
    fn only_the_second_choice_starts_again() {
        for (answer, yes) in [(None, false), (Some(0), false), (Some(1), true)] {
            let ask: QuestionPrompt = Arc::new(move |question| {
                assert_eq!(question.title, "That's not the password.");
                assert_eq!(
                    question.body,
                    ["Forgot it? Start again with an empty vault. Nothing is lost: this one was never used."]
                );
                assert_eq!(question.selected, 0, "Enter alone must change nothing");
                assert_eq!(question.choices[1], "Start again with an empty vault");
                answer
            });
            assert_eq!(offer_to_start_again(&ask), yes);
        }
    }

    /// Asks with these answers, one for each page. Returns what came of it and the
    /// titles of the pages.
    fn helps(answers: &[Option<usize>]) -> (Helps, Vec<String>) {
        use std::sync::Mutex;
        let answers = Mutex::new(answers.to_vec());
        let pages = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&pages);
        let ask: QuestionPrompt = Arc::new(move |question| {
            assert_eq!(question.selected, 0, "Enter alone must change nothing");
            seen.lock().unwrap().push(question.title);
            answers.lock().unwrap().remove(0)
        });
        let helps = what_helps(&ask, FreshStart::plan);
        drop(ask);
        (helps, Arc::try_unwrap(pages).unwrap().into_inner().unwrap())
    }

    #[test]
    fn only_a_yes_on_the_second_page_leads_to_a_fresh_start() {
        const WRONG: &str = "That's not the password.";
        const SURE: &str = "Start from the beginning?";
        for (answers, pages) in [
            (&[Some(0)][..], &[WRONG][..]),
            (&[None], &[WRONG]),
            (&[Some(2), None], &[WRONG, SURE]),
            (&[Some(2), Some(0), Some(0)], &[WRONG, SURE, WRONG]),
        ] {
            assert_eq!(
                helps(answers),
                (
                    Helps::EnterAgain,
                    pages.iter().map(|page| (*page).into()).collect()
                ),
                "{answers:?}"
            );
        }
        assert_eq!(helps(&[Some(1)]).0, Helps::RecoveryKey);
        assert_eq!(helps(&[Some(2), Some(0), Some(1)]).0, Helps::RecoveryKey);
        let (yes, pages) = helps(&[Some(2), Some(1)]);
        assert!(matches!(yes, Helps::FreshStart(_)), "{yes:?}");
        assert_eq!(pages, [WRONG, SURE]);
    }

    #[test]
    fn the_second_page_says_what_stays_behind_in_four_sentences() {
        let folder = Path::new("/srv/cortexkit.before-20261225-182233");
        let page = before_a_fresh_start(folder, None);
        let text = page.body.join(" ");
        assert!(
            text.contains("the folder moves to /srv/cortexkit.before-20261225-182233 "),
            "the whole path can be copied: {text}"
        );
        for word in [
            "sign-ins",
            "saved keys",
            "chats",
            "memories",
            "phone",
            "other computers",
        ] {
            assert!(text.contains(word), "{word}: {text}");
        }
        assert_eq!(text.matches(". ").count() + 2, 4, "{text}");
        assert_eq!(page.choices, ["Go back", "Start from the beginning"]);

        let account = Path::new("/home/ada/state/account.before-20261225-182233");
        let text = before_a_fresh_start(folder, Some(account)).body.join(" ");
        assert!(
            text.contains(" moves to /srv/cortexkit.before-20261225-182233 and the one with your account's sign-in to /home/ada/state/account.before-20261225-182233 "),
            "{text}"
        );
        assert_eq!(text.matches(". ").count() + 2, 4, "{text}");
    }

    #[test]
    fn only_a_vault_that_says_so_has_a_password() {
        assert!(has_password(Some(&json!({"key_source": "password"}))));
        for status in [json!({"key_source": "keyring"}), json!({"open": true})] {
            assert!(!has_password(Some(&status)), "{status}");
        }
        assert!(!has_password(None));
    }

    #[cfg(unix)]
    #[test]
    fn the_recovery_command_can_be_copied_for_every_folder() {
        for (folder, shown) in [
            ("/srv/cortexkit/claustrum", "/srv/cortexkit/claustrum"),
            ("/srv/my data/claustrum", "'/srv/my data/claustrum'"),
            ("/srv/ada's/claustrum", r"'/srv/ada'\''s/claustrum'"),
        ] {
            let command = format!("ck auth recover --data-dir {shown}");
            assert_eq!(
                recovery_of_running_vault(Path::new(folder), true),
                [
                    "Forgot it? You need your recovery key. In another terminal, run:",
                    "  ck module stop claustrum",
                    &format!("  {command}"),
                    "  ck module start claustrum",
                ]
            );
            assert_eq!(
                recovery_while_setup_waits(Path::new(folder)),
                [
                    "Forgot it? You need your recovery key. Run this in another terminal while Setup waits here:",
                    &format!("  {command}"),
                ]
            );
        }
    }

    #[test]
    fn only_the_line_with_the_folder_is_kept() {
        let line = "The empty vault that was here is now in `/srv/claustrum.empty-1`.";
        let said = format!("correct horse battery\nwarning: something\n{line}\n");
        let kept = |text: &str| old_vault_line(said.as_bytes(), &password(text));
        assert_eq!(kept("correct horse battery"), Some(line));
        assert_eq!(kept("claustrum.empty-1"), None);
        assert_eq!(old_vault_line(b"\xff", &password("any")), None);
    }

    #[test]
    fn modules_that_read_the_vault_wait_for_it() {
        for module in [
            "claustrum",
            "broca",
            "thalamus-harness",
            "engram",
            "ckbus",
            "basal",
        ] {
            assert!(waits_for_vault(module), "{module}");
        }
        for module in ["insula", "cingulate", "nats-server", "example"] {
            assert!(!waits_for_vault(module), "{module}");
        }
    }
}
