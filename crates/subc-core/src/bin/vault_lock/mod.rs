//! Vault health for `ck health`, `ck setup` and `ck upgrade`.
//!
//! Setup and upgrade can open a vault that waits for a password before making
//! changes. With a person at the terminal they hand the password to `ck auth
//! unlock`. Without one they stop. Other lock reasons don't block a run, since
//! a new version can fix what is wrong. After a
//! wrong password they say what helps. A plain `ck setup` does more: it offers to
//! put an empty vault in place of one that was never used, and to start from the
//! beginning where the vault holds something.

use std::{
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use ck_ui::setup::{Password, PasswordAnswer, PasswordForm, PASSWORD_TOO_SHORT, PASSWORD_WRONG};
use cortexkit_causes::Causes;
use serde_json::Value;
use subc_control::ClientControlRequest;
use subc_core::setup::{
    self,
    fresh_start::{self, FreshStart},
    left_over::VAULT_LOCKED,
    presentation,
    vault_password::{self, Helps, PasswordPrompt, QuestionPrompt, Replaced},
    CommandRunner, ModuleControl,
};

use super::{discover_connection_file, find_module, supervisor_list, CkClient};

const VAULT: &str = "claustrum";

/// What a run without a person says before it changes anything.
pub(super) fn locked() -> String {
    format!("{VAULT_LOCKED} Run `ck auth unlock`, then run this again. Forgot the password? Run `ck setup` in a terminal.")
}
const STILL_LOCKED: &str =
    "The vault took the password but is still locked. Run `ck health claustrum` to check it, then run this again.";

const NOT_REPLACED: &str =
    "Setup could not start again with an empty vault. See the log, then run `ck setup` again.";
const NOT_STARTED: &str =
    "The vault didn't start again. Run `ck module start claustrum`, then run `ck setup` again.";

/// How often the person may enter the password where nothing else is offered.
const TRIES: usize = 3;
/// A vault that has just started may not have a health report yet.
const START_TIMEOUT: Duration = Duration::from_secs(10);
/// An open vault reads its data before it reports healthy again.
const OPEN_TIMEOUT: Duration = Duration::from_secs(60);
const POLL_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Vault {
    /// There is no vault here yet, or no running service to ask about it.
    Unknown,
    /// The vault isn't locked. It can have other problems.
    Open,
    PasswordNeeded,
    /// The vault's own explanation, when entering a password would not open it.
    Closed(String),
    /// This run put it in place of one that was never used. It's open and empty.
    New,
}

impl Vault {
    pub(super) fn is_closed(&self) -> bool {
        matches!(self, Self::PasswordNeeded | Self::Closed(_))
    }
}

/// The vault's program in this installation. A `ck-auth` from anywhere else must
/// never get the password.
pub(super) fn vault_program() -> Option<PathBuf> {
    let program = setup::data_directory()
        .ok()?
        .join("bin")
        .join(format!("ck-auth{}", std::env::consts::EXE_SUFFIX));
    program.is_file().then_some(program)
}

/// Whether the installed vault is locked, from its own health report.
pub(super) async fn look(subc: Option<&Path>) -> Vault {
    look_with_causes(subc).await.0
}

pub(super) async fn look_with_causes(subc: Option<&Path>) -> (Vault, Option<Causes>) {
    if vault_program().is_none() {
        return (Vault::Unknown, None);
    }
    let Ok(connection) = discover_connection_file(subc) else {
        return (Vault::Unknown, None);
    };
    let Ok(mut client) = CkClient::connect(connection).await else {
        return (Vault::Unknown, None);
    };
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if let Some(state) = answer_with_causes(&mut client).await {
            return state;
        }
        let starting = supervisor_list(&mut client).await.is_ok_and(|modules| {
            find_module(&modules, VAULT).is_some_and(|vault| {
                matches!(vault["state"].as_str(), Some("starting" | "restarting"))
            })
        });
        if !starting || Instant::now() >= deadline {
            return (Vault::Open, None);
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// What the vault itself says now, or `None` if it doesn't run or gives no answer.
pub(super) async fn answer(client: &mut CkClient) -> Option<Vault> {
    answer_with_health(client).await.map(|(state, _)| state)
}

pub(super) async fn answer_with_health(client: &mut CkClient) -> Option<(Vault, Value)> {
    let report = client
        .rpc_value(ClientControlRequest::SupervisorHealthProbe {
            module_id: VAULT.into(),
        })
        .await
        .ok()?;
    Some((state_in(&report)?, report))
}

async fn answer_with_causes(client: &mut CkClient) -> Option<(Vault, Option<Causes>)> {
    let (vault, report) = answer_with_health(client).await?;
    let causes = Causes::from_object(&report).map(|origin| {
        Causes::new(
            origin
                .into_vec()
                .into_iter()
                .map(|mut cause| {
                    cause.module.get_or_insert_with(|| VAULT.into());
                    cause
                })
                .collect(),
        )
        .expect("the vault's cause list keeps its size")
    });
    Some((vault, causes))
}

/// What stands above a list of all modules' health while the vault is locked. Most
/// modules report a problem then, and only this one is the person's to solve.
pub(super) fn above_health(modules: &[Value]) -> Option<String> {
    let report = modules.iter().find(|module| module["module_id"] == VAULT)?;
    match state_in(report)? {
        Vault::PasswordNeeded => Some(format!(
            "{VAULT_LOCKED} Other parts wait for it. Enter its password: ck auth unlock"
        )),
        Vault::Closed(summary) => Some(summary),
        _ => None,
    }
}

/// The state in a health report, or `None` if the vault hasn't reported yet.
pub(super) fn state_in(report: &Value) -> Option<Vault> {
    match report["metrics"]["locked"].as_str() {
        Some(vault_password::PASSWORD_NEEDED) => Some(Vault::PasswordNeeded),
        Some(reason) => Some(Vault::Closed(vault_password::closed_summary(
            reason,
            report["summary"].as_str(),
        ))),
        None => (report["status"] != "unknown").then_some(Vault::Open),
    }
}

/// Why a locked vault stays locked.
#[derive(Debug, PartialEq)]
pub(super) enum Refusal {
    /// Say this sentence. Nothing was changed.
    Say(String),
    Reported(String, Causes),
    /// Nobody answered the question any more, for example because of Ctrl-C.
    Unanswered,
}

/// How a run offers to start again: with an empty vault, or from the beginning.
/// Only one where [`setup::renews_vault`] is true may have it.
pub(super) struct StartAgain<'a> {
    pub(super) ask: QuestionPrompt,
    /// Filled when the person has neither the password nor the recovery key and
    /// agrees to start from the beginning. The question for the password ends
    /// then without an answer, and nothing was changed yet.
    pub(super) fresh_start: &'a mut Option<FreshStart>,
    /// Stops and starts the vault. Without one, a new connection does.
    pub(super) control: Option<ModuleControl>,
}

/// Opens the vault if it is locked, before anything changes. `prompt` is there
/// only when a person can answer it.
pub(super) async fn open(
    subc: Option<&Path>,
    prompt: Option<&PasswordPrompt>,
    start_again: Option<StartAgain<'_>>,
) -> Result<Vault, Refusal> {
    open_seen(subc, look_with_causes(subc).await, prompt, start_again).await
}

/// Use the same health report for Setup's opening page and the decision to unlock.
pub(super) async fn open_seen(
    subc: Option<&Path>,
    (seen, origin): (Vault, Option<Causes>),
    prompt: Option<&PasswordPrompt>,
    start_again: Option<StartAgain<'_>>,
) -> Result<Vault, Refusal> {
    if seen != Vault::PasswordNeeded {
        return Ok(seen);
    }
    let (mut offers, control) = start_again
        .map(|start_again| {
            let offers = Offers {
                ask: start_again.ask,
                fresh_start: start_again.fresh_start,
            };
            (offers, start_again.control)
        })
        .unzip();
    let mut vault = Installed {
        subc,
        control: control.flatten(),
    };
    match (
        ask_and_unlock(prompt, offers.as_mut(), &mut vault).await,
        origin,
    ) {
        (Err(Refusal::Say(sentence)), Some(origin)) if prompt.is_none() => {
            Err(Refusal::Reported(sentence, origin))
        }
        (other, _) => other,
    }
}

/// What a person is offered besides another try. See [`StartAgain`].
struct Offers<'a> {
    ask: QuestionPrompt,
    fresh_start: &'a mut Option<FreshStart>,
}

/// What the question for the password does with the vault.
trait LockedVault {
    /// The exit code of `ck auth unlock`.
    fn unlock(&mut self, password: &Password) -> Result<Option<i32>, String>;
    /// The answer of `ck auth key status --json`.
    fn key_status(&mut self) -> Option<Value>;
    /// Stops the vault, has it replaced if it was never used, and starts it. An
    /// error is a sentence for the person.
    fn replace(&mut self, password: &Password) -> Result<Replaced, &'static str>;
    /// Whether the running vault says that it isn't locked any more.
    async fn is_open(&mut self) -> bool;
    fn recovery(&self, waiting: bool) -> Vec<String>;
}

struct Installed<'a> {
    subc: Option<&'a Path>,
    control: Option<ModuleControl>,
}

impl LockedVault for Installed<'_> {
    fn unlock(&mut self, password: &Password) -> Result<Option<i32>, String> {
        let program = vault_program().ok_or("the vault's program is gone")?;
        let mut command = Command::new(&program);
        if let Some(path) = self.subc {
            command.env("SUBC_CONNECTION_FILE", path);
        }
        command.args(["unlock", "--password-stdin"]);
        presentation::log(format!("$ {} unlock --password-stdin", program.display()));
        vault_password::run_with_password(&mut command, password)
            .map(|status| status.code())
            .map_err(|error| error.to_string())
    }

    fn key_status(&mut self) -> Option<Value> {
        let answer = setup::SystemCommandRunner
            .run(
                &vault_program()?.to_string_lossy(),
                &["key", "status", "--json"].map(str::to_owned),
            )
            .ok()
            .filter(|answer| answer.success)?;
        serde_json::from_str(&answer.stdout).ok()
    }

    fn replace(&mut self, password: &Password) -> Result<Replaced, &'static str> {
        fn because<E: std::fmt::Display>(sentence: &'static str) -> impl FnOnce(E) -> &'static str {
            move |error| {
                presentation::log(format!("starting again with an empty vault: {error}"));
                sentence
            }
        }

        let program = vault_program().ok_or(NOT_REPLACED)?;
        if self.control.is_none() {
            let control = ModuleControl::for_vault(self.subc).map_err(because(NOT_REPLACED))?;
            self.control = Some(control);
        }
        let control = self.control.as_ref().ok_or(NOT_REPLACED)?;
        let stopped = control.set_vault_recovery_running(false);
        let replaced = stopped
            .is_ok()
            .then(|| vault_password::replace_empty(&program, password));
        // The vault may have stopped even if the answer to that got lost.
        let started = control.set_vault_recovery_running(true);
        stopped.map_err(because(NOT_REPLACED))?;
        started.map_err(because(NOT_STARTED))?;
        replaced.ok_or(NOT_REPLACED)?.map_err(because(NOT_REPLACED))
    }

    async fn is_open(&mut self) -> bool {
        !look(self.subc).await.is_closed()
    }

    fn recovery(&self, waiting: bool) -> Vec<String> {
        let Ok(data) = setup::data_directory() else {
            return Vec::new();
        };
        vault_password::recovery_of_running_vault(&data.join(VAULT), waiting)
    }
}

async fn ask_and_unlock(
    prompt: Option<&PasswordPrompt>,
    mut offers: Option<&mut Offers<'_>>,
    vault: &mut impl LockedVault,
) -> Result<Vault, Refusal> {
    let Some(prompt) = prompt else {
        return Err(Refusal::Say(locked()));
    };
    let mut form = PasswordForm::unlock_vault();
    let mut holds_something = false;
    let mut help = Vec::new();
    let mut tries = TRIES;
    while tries > 0 {
        tries -= 1;
        let password = prompt(form).ok_or(Refusal::Unanswered)?;
        let unlocked = vault.unlock(&password);
        if unlocked == Ok(Some(0)) {
            return wait_until_open(vault).await.map(|()| Vault::Open);
        }
        let key_status = vault.key_status();
        if vault_password::is_open(key_status.as_ref()) {
            // The person has recovered it in another terminal meanwhile.
            return wait_until_open(vault).await.map(|()| Vault::Open);
        }
        if unlocked != Ok(Some(vault_password::WRONG_PASSWORD)) {
            presentation::log(format!(
                "ck auth unlock didn't open the vault: {unlocked:?}"
            ));
            return Err(Refusal::Say(locked()));
        }
        form = PasswordForm::unlock_vault();
        help.clear();
        if holds_something || !vault_password::never_used(key_status.as_ref()) {
            let offers = offers.as_deref_mut();
            let Some(offers) = offers.filter(|_| fresh_start::AVAILABLE) else {
                let without_key = || vault_password::FRESH_START_IN_SETUP.to_owned();
                let mut note = vault.recovery(true);
                note.push(without_key());
                form = form.with_status(PASSWORD_WRONG).with_note(&note);
                help = vault.recovery(false);
                help.push(without_key());
                continue;
            };
            match vault_password::what_helps(&offers.ask, FreshStart::plan) {
                Helps::EnterAgain => {}
                Helps::RecoveryKey => form = form.with_note(&vault.recovery(true)),
                Helps::FreshStart(fresh_start) => {
                    *offers.fresh_start = Some(fresh_start);
                    return Err(Refusal::Unanswered);
                }
            }
            // They were asked how to go on, and this is the answer.
            tries = TRIES;
            continue;
        }
        let Some(offers) = offers.as_deref_mut() else {
            help.push(vault_password::START_AGAIN_IN_SETUP.to_owned());
            form = form.with_status(PASSWORD_WRONG).with_note(&help);
            continue;
        };
        if vault_password::offer_to_start_again(&offers.ask) {
            if replace(prompt, vault)? {
                return wait_until_open(vault).await.map(|()| Vault::New);
            }
            holds_something = true;
            form = form.with_note(&vault.recovery(true));
            help = vault.recovery(false);
        }
    }
    let mut lines = vec![format!(
        "{PASSWORD_WRONG} Run `ck auth unlock`, then run this again."
    )];
    lines.append(&mut help);
    Err(Refusal::Say(lines.join("\n")))
}

async fn wait_until_open(vault: &mut impl LockedVault) -> Result<(), Refusal> {
    let deadline = Instant::now() + OPEN_TIMEOUT;
    while !vault.is_open().await {
        if Instant::now() >= deadline {
            return Err(Refusal::Say(STILL_LOCKED.into()));
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    Ok(())
}

/// Asks for a new password and has the vault replaced. False when the vault
/// holds something after all, and then nothing was changed.
fn replace(prompt: &PasswordPrompt, vault: &mut impl LockedVault) -> Result<bool, Refusal> {
    let mut form = PasswordForm::choose_for_vault();
    loop {
        let password = prompt(form).ok_or(Refusal::Unanswered)?;
        match vault.replace(&password) {
            Ok(Replaced::Yes) => return Ok(true),
            Ok(Replaced::HoldsSomething) => return Ok(false),
            Ok(Replaced::TooShort) => {
                form = PasswordForm::choose_for_vault().with_status(PASSWORD_TOO_SHORT);
            }
            Err(sentence) => return Err(Refusal::Say(sentence.into())),
        }
    }
}

/// How `ck upgrade` asks: on the terminal where it asks about the backup.
/// Ctrl-C ends ck, because nothing has begun yet.
pub(super) fn upgrade_prompt() -> Option<PasswordPrompt> {
    use std::io::{self, IsTerminal};

    (io::stdin().is_terminal() && io::stderr().is_terminal()).then(|| {
        let prompt: PasswordPrompt = std::sync::Arc::new(|form| {
            let answer = presentation::ask_password(form, &mut io::stderr().lock());
            match answer {
                Ok(PasswordAnswer::Entered(password)) => Some(password),
                Ok(PasswordAnswer::Interrupted) => {
                    super::ck_terminal_confirm::finish();
                    std::process::exit(130);
                }
                Err(error) => {
                    tracing::debug!(%error, "could not ask for the vault's password");
                    None
                }
            }
        });
        prompt
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    #[test]
    fn a_locked_vault_stands_above_the_health_of_all_modules() {
        let row = |module: &str, metrics: Value| json!({"module_id": module, "status": "degraded", "metrics": metrics});
        let locked = json!({"locked": "password_needed"});
        let modules = [row("aft", json!({})), row("claustrum", locked.clone())];
        assert_eq!(
            above_health(&modules).as_deref(),
            Some("Your vault is locked since this computer started. Other parts wait for it. Enter its password: ck auth unlock")
        );
        for open in [
            vec![row("claustrum", json!({}))],
            vec![row("aft", locked)],
            Vec::new(),
        ] {
            assert_eq!(above_health(&open), None);
        }
    }

    #[test]
    fn only_the_health_metric_says_that_the_vault_is_locked() {
        let report = |status: &str, metrics: Value| json!({"status": status, "detail": "Locked. Enter the vault's password with `ck auth unlock`.", "metrics": metrics});
        assert_eq!(
            state_in(&report("degraded", json!({"locked": "password_needed"}))),
            Some(Vault::PasswordNeeded)
        );
        assert_eq!(state_in(&report("degraded", json!({}))), Some(Vault::Open));
        assert_eq!(state_in(&report("ok", Value::Null)), Some(Vault::Open));
        assert_eq!(state_in(&report("unknown", Value::Null)), None);
    }

    #[test]
    fn a_vault_closed_without_a_password_shows_its_own_summary() {
        for reason in ["key_missing", "key_store_unavailable", "other_lock"] {
            let report = json!({
                "module_id": "claustrum", "status": "degraded",
                "metrics": {"locked": reason}, "summary": "The system key is unavailable."
            });
            assert!(state_in(&report).unwrap().is_closed());
            assert_eq!(
                above_health(&[report]).as_deref(),
                Some("The system key is unavailable.")
            );
        }
    }

    /// A vault that answers from a script and writes down what is done with it.
    #[derive(Default)]
    struct Scripted {
        unlock: Vec<i32>,
        key_status: Value,
        replace: Vec<Replaced>,
        taken: Vec<String>,
        polls: usize,
    }

    fn typed(password: &Password) -> String {
        String::from_utf8(password.as_bytes().to_vec()).unwrap()
    }

    impl LockedVault for Scripted {
        fn unlock(&mut self, password: &Password) -> Result<Option<i32>, String> {
            self.taken.push(typed(password));
            Ok(Some(self.unlock.remove(0)))
        }

        fn key_status(&mut self) -> Option<Value> {
            Some(self.key_status.clone())
        }

        fn replace(&mut self, password: &Password) -> Result<Replaced, &'static str> {
            self.taken.push(format!("replace: {}", typed(password)));
            Ok(self.replace.remove(0))
        }

        async fn is_open(&mut self) -> bool {
            self.polls += 1;
            self.polls > 2
        }

        fn recovery(&self, waiting: bool) -> Vec<String> {
            vault_password::recovery_of_running_vault(Path::new("/srv/claustrum"), waiting)
        }
    }

    /// Asks with one typed password per question. `offer` is the answer to the
    /// offer to start again, or `None` for a run that may not offer it. Returns
    /// the result, what each question said besides its usual text, and how often
    /// the offer came.
    async fn asking(
        vault: &mut Scripted,
        offer: Option<Option<usize>>,
    ) -> (Result<Vault, Refusal>, Vec<String>, usize) {
        let said = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&said);
        let prompt: PasswordPrompt = Arc::new(move |mut form| {
            let page = form.page();
            let mut said = seen.lock().unwrap();
            let usual = if page.fields.len() == 2 {
                PasswordForm::choose_for_vault().page().body
            } else {
                vec!["Your vault is locked since this computer started. Enter its password.".into()]
            };
            assert_eq!(page.body[..usual.len()], usual);
            let mut extra = page.body[usual.len()..].to_vec();
            extra.insert(0, page.status);
            said.push(extra.join("\n"));
            form.paste(&format!("password {}", said.len()));
            Some(form.into_password())
        });
        let offers = Arc::new(Mutex::new(0));
        let ask = offer.map(|answer| {
            let offers = Arc::clone(&offers);
            let ask: QuestionPrompt = Arc::new(move |_| {
                *offers.lock().unwrap() += 1;
                answer
            });
            ask
        });
        let mut fresh_start = None;
        let mut offered = ask.map(|ask| Offers {
            ask,
            fresh_start: &mut fresh_start,
        });
        let result = ask_and_unlock(Some(&prompt), offered.as_mut(), vault).await;
        assert_eq!(fresh_start, None);
        if result.is_ok() {
            assert_eq!(vault.polls, 3, "it waits until the vault is open");
        } else {
            assert_eq!(vault.polls, 0);
        }
        let said = said.lock().unwrap().clone();
        let offers = *offers.lock().unwrap();
        (result, said, offers)
    }

    const NEEDS_RECOVERY_KEY: &str =
        "Forgot it? You need your recovery key. In another terminal, run:
  ck module stop claustrum
  ck auth recover --data-dir /srv/claustrum
  ck module start claustrum";
    const NO_RECOVERY_KEY: &str =
        "No recovery key? Run `ck setup` in a terminal. There you can start from the beginning.";
    const STILL_WRONG: &str = "That's not the password. Run `ck auth unlock`, then run this again.
Forgot it? You need your recovery key. Run:
  ck module stop claustrum
  ck auth recover --data-dir /srv/claustrum
  ck module start claustrum";

    #[tokio::test]
    async fn the_right_password_opens_the_vault_also_after_a_wrong_one() {
        let mut vault = Scripted {
            unlock: vec![52, 0],
            ..Scripted::default()
        };
        let (result, said, _) = asking(&mut vault, None).await;
        assert_eq!(result, Ok(Vault::Open));
        assert_eq!(said[0], "");
        assert!(said[1].starts_with("That's not the password."), "{said:?}");
        assert_eq!(vault.taken, ["password 1", "password 2"]);
    }

    #[tokio::test]
    async fn a_vault_that_may_hold_something_is_never_replaced() {
        for key_status in [
            json!({"key_source": "password", "open": false}),
            json!({"key_source": "password", "open": false, "never_used": false}),
        ] {
            let mut vault = Scripted {
                unlock: vec![52, 52, 52, 0],
                key_status,
                ..Scripted::default()
            };
            // This is `ck upgrade`, which offers nothing.
            let (result, said, _) = asking(&mut vault, None).await;
            assert_eq!(
                result,
                Err(Refusal::Say(format!("{STILL_WRONG}\n{NO_RECOVERY_KEY}")))
            );
            let wrong =
                format!("That's not the password.\n\n{NEEDS_RECOVERY_KEY}\n{NO_RECOVERY_KEY}");
            assert_eq!(said, ["", &wrong, &wrong]);
            assert_eq!(vault.taken, ["password 1", "password 2", "password 3"]);
        }
    }

    /// Runs with one answer for each page and a wrong password each time. Returns
    /// the result, whether a fresh start is wanted, the titles of the pages and
    /// what the vault was asked.
    #[cfg(unix)]
    async fn forgetting(
        key_status: Value,
        answers: &[usize],
        passwords: usize,
    ) -> (Result<Vault, Refusal>, bool, Vec<String>, Vec<String>) {
        let mut vault = Scripted {
            unlock: vec![52; passwords],
            key_status,
            ..Scripted::default()
        };
        let left = Arc::new(Mutex::new(passwords));
        let prompt: PasswordPrompt = Arc::new(move |mut form| {
            let mut left = left.lock().unwrap();
            *left = left.checked_sub(1)?;
            form.paste("a wrong one");
            Some(form.into_password())
        });
        let titles = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&titles);
        let answers = Mutex::new(answers.to_vec());
        let ask: QuestionPrompt = Arc::new(move |question| {
            seen.lock().unwrap().push(question.title);
            Some(answers.lock().unwrap().remove(0))
        });
        let mut fresh_start = None;
        let mut offers = Offers {
            ask,
            fresh_start: &mut fresh_start,
        };
        let result = ask_and_unlock(Some(&prompt), Some(&mut offers), &mut vault).await;
        let titles = titles.lock().unwrap().clone();
        (result, fresh_start.is_some(), titles, vault.taken)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_used_vault_offers_the_way_back_the_key_and_a_fresh_start() {
        const WRONG: &str = "That's not the password.";
        const SURE: &str = "Start from the beginning?";
        let used = || json!({"key_source": "password", "open": false, "never_used": false});
        // Four times "Enter the password again", so nobody is sent away.
        let (result, fresh, pages, taken) = forgetting(used(), &[0; 4], 4).await;
        assert_eq!((result, fresh), (Err(Refusal::Unanswered), false));
        assert_eq!(pages, [WRONG; 4]);
        assert_eq!(taken, ["a wrong one"; 4]);

        let (_, fresh, pages, _) = forgetting(used(), &[2, 0, 0], 1).await;
        assert!(!fresh, "the second page was left with \"Go back\"");
        assert_eq!(pages, [WRONG, SURE, WRONG]);
        let (result, fresh, pages, taken) = forgetting(used(), &[2, 1], 1).await;
        assert_eq!((result, fresh), (Err(Refusal::Unanswered), true));
        assert_eq!(pages, [WRONG, SURE]);
        assert_eq!(taken, ["a wrong one"], "the vault itself stays as it is");

        // One that was never used has its own offer.
        let unused = json!({"key_source": "password", "open": false, "never_used": true});
        let (_, fresh, pages, _) = forgetting(unused, &[0], 1).await;
        assert!(!fresh);
        assert_eq!(pages, [WRONG]);
    }

    fn never_used(unlock: Vec<i32>, replace: Vec<Replaced>) -> Scripted {
        Scripted {
            unlock,
            key_status: json!({"key_source": "password", "open": false, "never_used": true}),
            replace,
            ..Scripted::default()
        }
    }

    #[tokio::test]
    async fn a_yes_puts_an_empty_vault_in_place_of_one_that_was_never_used() {
        let mut vault = never_used(vec![52], vec![Replaced::TooShort, Replaced::Yes]);
        let (result, said, offers) = asking(&mut vault, Some(Some(1))).await;
        assert_eq!(result, Ok(Vault::New));
        assert_eq!(offers, 1);
        assert_eq!(said, ["", "", "Use at least 12 characters."]);
        assert_eq!(
            vault.taken,
            ["password 1", "replace: password 2", "replace: password 3"]
        );
    }

    #[tokio::test]
    async fn a_no_changes_nothing_and_other_runs_point_to_setup() {
        for answer in [Some(0), None] {
            let mut vault = never_used(vec![52, 52, 52], Vec::new());
            let (result, said, offers) = asking(&mut vault, Some(answer)).await;
            assert_eq!(
                result,
                Err(Refusal::Say(
                    "That's not the password. Run `ck auth unlock`, then run this again.".into()
                ))
            );
            assert_eq!(offers, 3);
            assert_eq!(said, ["", "", ""]);
        }
        let hint = "Forgot it? Run `ck setup`. There you can start again with an empty vault.";
        let mut vault = never_used(vec![52, 52, 52], Vec::new());
        let (result, said, _) = asking(&mut vault, None).await;
        assert_eq!(
            result,
            Err(Refusal::Say(format!(
                "That's not the password. Run `ck auth unlock`, then run this again.\n{hint}"
            )))
        );
        assert_eq!(said[1], format!("That's not the password.\n\n{hint}"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_vault_that_holds_something_after_all_is_not_offered_again() {
        let mut vault = never_used(vec![52, 52, 0], vec![Replaced::HoldsSomething]);
        let (result, said, offers) = asking(&mut vault, Some(Some(1))).await;
        assert_eq!(result, Ok(Vault::Open));
        // The second page is the one for a vault that holds something, and its
        // second choice is the recovery key.
        assert_eq!(offers, 2);
        for note in &said[2..] {
            assert_eq!(*note, format!("\n\n{NEEDS_RECOVERY_KEY}"));
        }
        assert_eq!(said.len(), 4);
        assert_eq!(vault.taken.len(), 4, "it was replaced only once");
    }

    #[tokio::test]
    async fn a_vault_recovered_in_another_terminal_is_open() {
        let mut vault = Scripted {
            unlock: vec![1],
            key_status: json!({"key_source": "system-credential", "open": true}),
            ..Scripted::default()
        };
        assert_eq!(asking(&mut vault, None).await.0, Ok(Vault::Open));
    }

    #[tokio::test]
    async fn without_a_person_or_with_another_failure_the_vault_stays_locked() {
        let refusal = Err(Refusal::Say(
            "Your vault is locked since this computer started. Run `ck auth unlock`, then run this again. Forgot the password? Run `ck setup` in a terminal.".into(),
        ));
        let mut other = Scripted {
            unlock: vec![2],
            ..Scripted::default()
        };
        assert_eq!(asking(&mut other, None).await.0, refusal);
        let mut untouched = never_used(Vec::new(), Vec::new());
        let ask: QuestionPrompt = Arc::new(|_| panic!("nobody can answer"));
        let mut fresh_start = None;
        let mut offers = Offers {
            ask,
            fresh_start: &mut fresh_start,
        };
        let nobody = ask_and_unlock(None, Some(&mut offers), &mut untouched).await;
        assert_eq!(nobody, refusal);
        let left: PasswordPrompt = Arc::new(|_| None);
        let left = ask_and_unlock(Some(&left), Some(&mut offers), &mut untouched).await;
        assert_eq!(left, Err(Refusal::Unanswered));
        assert!(untouched.taken.is_empty());
    }
}
