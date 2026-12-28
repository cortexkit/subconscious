use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    time::Duration,
};

use subc_core::{
    stack::{
        RestartAnswer, RestartRequest, Stack, StackResult, WindowCheck, RESTART_HELP, START_HELP,
        START_TIMEOUT, STATUS_TIMEOUT, STOP_HELP, STOP_TIMEOUT,
    },
    window::Windows,
};

use super::{CkError, Command, JsonOutput};

pub(super) mod apart;
mod restart;
pub(super) mod unfinished;

pub(super) const HELP: &str = "ck stack - manage the stack

usage:
  ck stack stop [--timeout <secs>] [--json]    stop and wait for the stack (default: 70 s)
  ck stack start [--timeout <secs>] [--json]   start and wait for health (default: 120 s)
  ck stack restart [--timeout <secs>] [--json]  restart and wait for health (default: 120 s for start)
  ck stack status [--timeout <secs>] [--quick] [--json]
                                               report status, even offline (default: 2 s);
                                               --quick doesn't look for what setup left undone";

pub(super) enum Action {
    Stop(Duration),
    Start(Duration),
    Restart(Restart),
    Status { timeout: Duration, quick: bool },
}

pub(super) struct Restart {
    timeout: Duration,
    /// Set in the process that does the work of another `ck`.
    detached: Option<String>,
}

impl Restart {
    fn asked_for(timeout: Duration) -> Action {
        Action::Restart(Self {
            timeout,
            detached: None,
        })
    }
}

pub(super) fn parse(tail: &[OsString]) -> Result<Command, CkError> {
    let Some((verb, flags)) = tail.split_first() else {
        return Ok(Command::Help(HELP.into()));
    };
    // Only `ck` itself writes this form.
    if let ("restart", [word, token, flags @ ..]) = (&*verb.to_string_lossy(), flags) {
        if let Some(token) = token
            .to_str()
            .filter(|token| word == apart::DETACHED && RestartRequest::is_token(token))
        {
            let mut command = with_timeout(flags, Restart::asked_for, START_TIMEOUT, None)?;
            if let Command::Stack(Action::Restart(restart)) = &mut command {
                restart.detached = Some(token.to_owned());
            }
            return Ok(command);
        }
    }
    let (action, default, detail): (fn(Duration) -> Action, _, _) = match verb.to_str() {
        Some("stop") => (Action::Stop, STOP_TIMEOUT, Some(STOP_HELP)),
        Some("start") => (Action::Start, START_TIMEOUT, Some(START_HELP)),
        Some("restart") => (Restart::asked_for, START_TIMEOUT, Some(RESTART_HELP)),
        Some("status") => {
            let (quick, flags): (Vec<_>, Vec<_>) =
                flags.iter().cloned().partition(|flag| flag == "--quick");
            let action = if quick.is_empty() {
                |timeout| Action::Status {
                    timeout,
                    quick: false,
                }
            } else {
                |timeout| Action::Status {
                    timeout,
                    quick: true,
                }
            };
            return with_timeout(&flags, action, STATUS_TIMEOUT, None);
        }
        Some("help" | "-h" | "--help") => return Ok(Command::Help(HELP.into())),
        _ => {
            return Err(CkError::Usage(format!(
                "unknown stack verb {verb:?}\n\n{HELP}"
            )))
        }
    };
    with_timeout(flags, action, default, detail)
}

fn with_timeout(
    flags: &[OsString],
    action: fn(Duration) -> Action,
    default: Duration,
    detail: Option<&str>,
) -> Result<Command, CkError> {
    let timeout = match flags {
        [] => default,
        [flag, value] if flag == "--timeout" => value
            .to_str()
            .and_then(|value| value.parse::<u64>().ok())
            .map(Duration::from_secs)
            .ok_or_else(|| CkError::Usage("--timeout requires a whole number of seconds".into()))?,
        [flag] if flag == "-h" || flag == "--help" => {
            return Ok(Command::Help(match detail {
                Some(detail) => format!("{HELP}\n\n{detail}"),
                None => HELP.into(),
            }));
        }
        _ => return Err(CkError::Usage(HELP.into())),
    };
    Ok(Command::Stack(action(timeout)))
}

pub(crate) fn start(
    stack: Stack,
    timeout: Duration,
    window: impl FnOnce() -> WindowCheck,
) -> StackResult {
    stack.start(timeout, window)
}

pub(crate) fn request_restart(stack: &Stack) -> Result<RestartRequest, RestartAnswer> {
    stack.request_restart()
}

fn window_check(connection: Option<&Path>) -> WindowCheck {
    match Windows::discover(connection) {
        Ok(windows) => windows.stack_check(None),
        Err(error) => WindowCheck::Unreadable {
            id: "windows".into(),
            error: error.message,
        },
    }
}

pub(super) async fn run(
    action: Action,
    connection: Option<PathBuf>,
    output: JsonOutput,
) -> Result<(), CkError> {
    let action = match action {
        Action::Status { timeout, quick } => {
            return status(timeout, quick, connection, output).await;
        }
        Action::Restart(Restart {
            timeout,
            detached: None,
        }) => return restart::run(timeout, connection, output).await,
        change => change,
    };
    tokio::task::spawn_blocking(move || {
        let connection = connection.as_deref();
        let stack = Stack::current(connection);
        let (result, stopping) = match action {
            Action::Status { .. } => unreachable!("answered above"),
            Action::Restart(Restart { timeout, detached }) => {
                let token = detached.expect("answered above");
                // Nobody reads its output; the answer goes into a file.
                return stack.map_err(CkError::Message).map(|stack| {
                    stack.restart_for(&token, timeout, || window_check(connection));
                });
            }
            Action::Stop(timeout) => (
                stack.map_or_else(StackResult::refused, |stack| stack.stop(timeout)),
                true,
            ),
            Action::Start(timeout) => (
                stack.map_or_else(StackResult::refused, |stack| {
                    crate::stack_cli::start(stack, timeout, || window_check(connection))
                }),
                false,
            ),
        };
        output.completion(&result, result.exit.into(), || result.human(stopping))
    })
    .await
    .map_err(|error| CkError::Message(format!("stack command did not finish: {error}")))?
}

async fn status(
    timeout: Duration,
    quick: bool,
    connection: Option<PathBuf>,
    output: JsonOutput,
) -> Result<(), CkError> {
    let of_stack = connection.clone();
    let stack = tokio::task::spawn_blocking(move || {
        Stack::current(of_stack.as_deref()).and_then(|stack| stack.status(timeout))
    });
    let mut vault_health = None;
    let look = async {
        if quick {
            return None;
        }
        unfinished::look(connection.as_deref(), timeout, &mut vault_health).await
    };
    let (stack, left) = tokio::join!(stack, look);
    let mut status = stack
        .map_err(|error| CkError::Message(format!("stack command did not finish: {error}")))?
        .map_err(CkError::Usage)?;
    status.unfinished = left;
    status.set_unfinished_vault_health(vault_health.as_ref());
    if !quick {
        status.menu = None;
    }
    output.completion(&status, 0, || status.human())
}
