use std::{
    fs::File,
    io::{self, IsTerminal},
    path::Path,
};

use serde::Serialize;

use super::{
    belongs_to_another, finish_line, paste, refusal, unavailable, vault_for, Cause, Local, Refusal,
    Reply, Secret, EARLIER_UNREADABLE, MAX_BYTES, WORDS, WRONG,
};

pub(in crate::restore) enum Input {
    Stdin { run: Option<String> },
    Without { run: String },
}

impl Input {
    pub(in crate::restore) async fn send(self, connection: Option<&Path>) -> i32 {
        if matches!(&self, Self::Stdin { .. }) && io::stdin().is_terminal() {
            eprintln!("To enter a recovery key in a terminal, run ck restore --continue <run>.");
            return 2;
        }
        let result = self.submit(connection).await;
        let (result, code) = match &result {
            Ok(()) => (ResultWord::Accepted, 0),
            Err(rejected) => (
                ResultWord::Refused {
                    code: &rejected.reason.code,
                    message: &rejected.reason.message,
                    causes: rejected.reason.cause_rows(),
                    key_id: rejected.key_id.as_deref(),
                },
                1,
            ),
        };
        let mut line = serde_json::to_string(&Answer {
            schema: "ck.restore-key/v1",
            result,
        })
        .expect("a restore key answer is always JSON");
        line.push('\n');
        match super::super::cli::write_stdout(line.as_bytes()) {
            Ok(()) => code,
            Err(_) => 1,
        }
    }

    async fn submit(self, connection: Option<&Path>) -> Result<(), Rejected> {
        let wrong = |earlier| {
            Refusal::new(
                "recovery_key_wrong",
                if earlier { EARLIER_UNREADABLE } else { WRONG },
            )
        };
        let (run, words) = match self {
            Self::Stdin { run } => {
                let words = read_words().ok_or_else(|| wrong(run.is_some()))?;
                (run, Some(words))
            }
            Self::Without { run } => (Some(run), None),
        };
        let host = Local::connect(connection)
            .await
            .map_err(|_| unavailable())?;
        let vault = vault_for(&host).await.ok_or_else(unavailable)?;
        let (reply, key_id) = vault.tell_with_id(run.as_deref(), words).await;
        let reason = match reply {
            Reply::Accepted => return Ok(()),
            Reply::Wrong => wrong(run.is_some()),
            Reply::Refused("needs_sign_in") => {
                Refusal::new("needs_sign_in", "Sign in to CortexKit first.")
            }
            Reply::Refused("vault_locked") => {
                Refusal::new("vault_locked", "Unlock the vault first.")
            }
            Reply::Refused("recovery_other_key") if run.is_some() => Refusal {
                message: belongs_to_another(key_id.as_deref()).into(),
                ..refusal("recovery_other_key")
            },
            Reply::Refused(code) => refusal(code),
        };
        Err(Rejected {
            reason: Box::new(reason),
            key_id,
        })
    }
}

struct Rejected {
    reason: Box<Refusal>,
    key_id: Option<String>,
}

impl From<Refusal> for Rejected {
    fn from(reason: Refusal) -> Self {
        Self {
            reason: Box::new(reason),
            key_id: None,
        }
    }
}

#[derive(Serialize)]
struct Answer<'a> {
    schema: &'static str,
    #[serde(flatten)]
    result: ResultWord<'a>,
}

#[derive(Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
enum ResultWord<'a> {
    Accepted,
    Refused {
        code: &'a str,
        message: &'a str,
        #[serde(skip_serializing_if = "<[Cause]>::is_empty")]
        causes: std::borrow::Cow<'a, [Cause]>,
        #[serde(skip_serializing_if = "Option::is_none")]
        key_id: Option<&'a str>,
    },
}

fn read_words() -> Option<Secret> {
    let input = Secret::read_bounded(&mut unbuffered_stdin().ok()?, MAX_BYTES).ok()?;
    let text = std::str::from_utf8(input.as_bytes()).ok()?.trim();
    if text.split_whitespace().count() != WORDS {
        return None;
    }
    let mut words = Secret::with_capacity(MAX_BYTES);
    paste(&mut words, text).then(|| finish_line(words))
}

/// Read directly into the wiped buffer, not through the shared stdin buffer.
fn unbuffered_stdin() -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        io::stdin().as_fd().try_clone_to_owned().map(File::from)
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::{AsHandle, AsRawHandle};
        let stdin = io::stdin();
        if stdin.as_raw_handle().is_null() {
            return Err(io::Error::other("no standard input"));
        }
        stdin.as_handle().try_clone_to_owned().map(File::from)
    }
}
