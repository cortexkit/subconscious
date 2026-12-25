//! A vault that is locked since the computer started, seen by `ck setup` and
//! `ck upgrade` before they change anything.
//!
//! Both need the vault open: they give permissions, make keys and wait for
//! modules that read it. With a person at the terminal they ask for the vault's
//! password and hand it to `ck auth unlock`. Without one they stop.

use std::{
    future::Future,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use ck_ui::setup::{PasswordAnswer, PasswordForm, PASSWORD_WRONG};
use serde_json::Value;
use subc_control::ClientControlRequest;
use subc_core::setup::{
    self,
    left_over::VAULT_LOCKED,
    presentation,
    vault_password::{self, PasswordPrompt},
};

use super::{discover_connection_file, find_module, supervisor_list, CkClient};

const VAULT: &str = "claustrum";

/// What a run without a person says before it changes anything.
pub(super) fn locked() -> String {
    format!("{VAULT_LOCKED} Run `ck auth unlock`, then run this again.")
}
const STILL_LOCKED: &str =
    "The vault took the password but is still locked. Run `ck health claustrum` to check it, then run this again.";

/// How often the person may enter the password.
const TRIES: usize = 3;
/// A vault that has just started may not have a health report yet.
const START_TIMEOUT: Duration = Duration::from_secs(10);
/// An open vault reads its data before it reports healthy again.
const OPEN_TIMEOUT: Duration = Duration::from_secs(60);
const POLL_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Vault {
    /// There is no vault here yet, or no running service to ask about it.
    Unknown,
    /// The vault isn't locked. It can have other problems.
    Open,
    Locked,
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
    if vault_program().is_none() {
        return Vault::Unknown;
    }
    let Ok(connection) = discover_connection_file(subc) else {
        return Vault::Unknown;
    };
    let Ok(mut client) = CkClient::connect(connection).await else {
        return Vault::Unknown;
    };
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if let Some(state) = answer(&mut client).await {
            return state;
        }
        let starting = supervisor_list(&mut client).await.is_ok_and(|modules| {
            find_module(&modules, VAULT).is_some_and(|vault| {
                matches!(vault["state"].as_str(), Some("starting" | "restarting"))
            })
        });
        if !starting || Instant::now() >= deadline {
            return Vault::Open;
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// What the vault itself says now, or `None` if it doesn't run or gives no answer.
pub(super) async fn answer(client: &mut CkClient) -> Option<Vault> {
    let report = client
        .rpc_value(ClientControlRequest::SupervisorHealthProbe {
            module_id: VAULT.into(),
        })
        .await
        .ok()?;
    state_in(&report)
}

/// The state in a health report, or `None` if the vault hasn't reported yet.
fn state_in(report: &Value) -> Option<Vault> {
    if report["metrics"]["locked"] == "password_needed" {
        Some(Vault::Locked)
    } else {
        (report["status"] != "unknown").then_some(Vault::Open)
    }
}

/// Why a locked vault stays locked.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Refusal {
    /// Say this sentence. Nothing was changed.
    Say(String),
    /// Nobody answered the question any more, for example because of Ctrl-C.
    Unanswered,
}

/// Opens the vault if it is locked, before anything changes. `prompt` is there
/// only when a person can answer it.
pub(super) async fn open(
    subc: Option<&Path>,
    prompt: Option<&PasswordPrompt>,
) -> Result<Vault, Refusal> {
    let seen = look(subc).await;
    if seen != Vault::Locked {
        return Ok(seen);
    }
    ask_and_unlock(
        prompt,
        |password| {
            let program = vault_program().ok_or("the vault's program is gone")?;
            let mut command = Command::new(&program);
            if let Some(path) = subc {
                command.env("SUBC_CONNECTION_FILE", path);
            }
            command.args(["unlock", "--password-stdin"]);
            presentation::log(format!("$ {} unlock --password-stdin", program.display()));
            vault_password::run_with_password(&mut command, password)
                .map(|status| status.code())
                .map_err(|error| error.to_string())
        },
        || async move { look(subc).await != Vault::Locked },
    )
    .await
    .map(|()| Vault::Open)
}

async fn ask_and_unlock<F: Future<Output = bool>>(
    prompt: Option<&PasswordPrompt>,
    mut unlock: impl FnMut(&ck_ui::setup::Password) -> Result<Option<i32>, String>,
    mut is_open: impl FnMut() -> F,
) -> Result<(), Refusal> {
    let Some(prompt) = prompt else {
        return Err(Refusal::Say(locked()));
    };
    let mut form = PasswordForm::unlock_vault();
    for _ in 0..TRIES {
        let password = prompt(form).ok_or(Refusal::Unanswered)?;
        match unlock(&password) {
            Ok(Some(0)) => {
                let deadline = Instant::now() + OPEN_TIMEOUT;
                while !is_open().await {
                    if Instant::now() >= deadline {
                        return Err(Refusal::Say(STILL_LOCKED.into()));
                    }
                    tokio::time::sleep(POLL_INTERVAL).await;
                }
                return Ok(());
            }
            Ok(Some(vault_password::WRONG_PASSWORD)) => {
                form = PasswordForm::unlock_vault().with_status(PASSWORD_WRONG);
            }
            other => {
                presentation::log(format!("ck auth unlock didn't open the vault: {other:?}"));
                return Err(Refusal::Say(locked()));
            }
        }
    }
    Err(Refusal::Say(format!(
        "{PASSWORD_WRONG} Run `ck auth unlock`, then run this again."
    )))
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
    use std::{
        cell::RefCell,
        sync::{Arc, Mutex},
    };

    #[test]
    fn only_the_health_metric_says_that_the_vault_is_locked() {
        let report = |status: &str, metrics: Value| json!({"status": status, "detail": "Locked. Enter the vault's password with `ck auth unlock`.", "metrics": metrics});
        assert_eq!(
            state_in(&report("degraded", json!({"locked": "password_needed"}))),
            Some(Vault::Locked)
        );
        assert_eq!(state_in(&report("degraded", json!({}))), Some(Vault::Open));
        assert_eq!(state_in(&report("ok", Value::Null)), Some(Vault::Open));
        assert_eq!(state_in(&report("unknown", Value::Null)), None);
    }

    /// Runs the question with one typed password per exit code of
    /// `ck auth unlock`. Returns the result, what the question said each time and
    /// the passwords that reached the vault.
    async fn unlocking(codes: &[i32]) -> (Result<(), Refusal>, Vec<String>, Vec<String>) {
        let said = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&said);
        let prompt: PasswordPrompt = Arc::new(move |mut form| {
            let page = form.page();
            let mut said = seen.lock().unwrap();
            assert_eq!(
                page.body,
                ["Your vault is locked since this computer started. Enter its password."]
            );
            said.push(page.status);
            form.paste(&format!("password {}", said.len()));
            Some(form.into_password())
        });
        let taken = RefCell::new(Vec::new());
        let polls = RefCell::new(0);
        let result = ask_and_unlock(
            Some(&prompt),
            |password| {
                let mut taken = taken.borrow_mut();
                taken.push(String::from_utf8(password.as_bytes().to_vec()).unwrap());
                Ok(Some(codes[taken.len() - 1]))
            },
            || {
                *polls.borrow_mut() += 1;
                let open = *polls.borrow() > 2;
                async move { open }
            },
        )
        .await;
        if result.is_ok() {
            assert_eq!(*polls.borrow(), 3, "it waits until the vault is open");
        } else {
            assert_eq!(*polls.borrow(), 0);
        }
        let said = said.lock().unwrap().clone();
        (result, said, taken.into_inner())
    }

    #[tokio::test]
    async fn the_right_password_opens_the_vault_also_after_a_wrong_one() {
        let (result, said, taken) = unlocking(&[52, 0]).await;
        assert_eq!(result, Ok(()));
        assert_eq!(said, ["", "That's not the password."]);
        assert_eq!(taken, ["password 1", "password 2"]);
    }

    #[tokio::test]
    async fn three_wrong_passwords_end_the_run() {
        let (result, said, taken) = unlocking(&[52, 52, 52, 0]).await;
        assert_eq!(
            result,
            Err(Refusal::Say(
                "That's not the password. Run `ck auth unlock`, then run this again.".into()
            ))
        );
        assert_eq!(said.len(), 3);
        assert_eq!(taken.len(), 3);
    }

    #[tokio::test]
    async fn without_a_person_or_with_another_failure_the_vault_stays_locked() {
        let refusal = Err(Refusal::Say(
            "Your vault is locked since this computer started. Run `ck auth unlock`, then run this again.".into(),
        ));
        assert_eq!(unlocking(&[2]).await.0, refusal);
        let nobody = ask_and_unlock(
            None,
            |_| panic!("there is no password"),
            || async { panic!("nothing was unlocked") },
        )
        .await;
        assert_eq!(nobody, refusal);
        let left: PasswordPrompt = Arc::new(|_| None);
        let left = ask_and_unlock(
            Some(&left),
            |_| panic!("there is no password"),
            || async { panic!("nothing was unlocked") },
        )
        .await;
        assert_eq!(left, Err(Refusal::Unanswered));
    }
}
